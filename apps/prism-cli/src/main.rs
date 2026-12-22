//! Unified Prism CLI (`prism`): identity, pairing, streaming send/recv,
//! multi-camera studio switcher, and end-to-end selftest.

mod args;
mod bridge;
mod discovery;
mod ffmpeg;
mod interrupt;
mod media_io;
mod pairing;
mod studio;

use std::borrow::Cow;
use std::io::Write;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use prism::{identity, media::sender::max_strip_bytes, protocol::P2_DEFAULT_MTU_WIDTH};
use prism_hw::{HwDecoder, HwEncoder, HwEncoderConfig, HwProfile};
use prism_sdk::{
    BurstGroupSize, CipherSuite, CodecKind, FecMode, GeometryId, KeyIdentity, PixelFormat,
    PxvReader, PxvWriter, RateControlConfig, Receiver, Sender, StreamConfig, VideoFormat,
    VideoFrame, is_pxv_file, parse_public_key_hex,
};
use serde_json::json;

use args::{CodecChoice, Opts, parse_opts};
use media_io::{
    FfmpegReader, FrameSource, InputFrame, RemuxPipe, VideoSink, convert_pxv_frame, format_1080p,
    has_ext, pixel_format_name, probe_fps, synthetic_frame,
};
use studio::{StudioOpts, run_studio};

fn usage() {
    println!(
        "prism — Low-latency video transport CLI\n\n\
         Usage:\n  \
         prism identity [show|init|path] [--key-file PATH]\n  \
         prism pair --peer-pub PUB_HEX [--key-file PATH]\n  \
         prism selftest|loopback [--codec auto|hevc|hevc422|hevc10|h264|t4|l3|l2|raw] [--frames N] [--drop-rate P] [--mbps N] [--adaptive] [--json]\n  \
         prism send --peer IP:PORT --peer-pub PUB_HEX [--input FILE.mp4|.pxv|--synthetic] [--codec auto|...] [--mbps N] [--adaptive] [--key-file PATH]\n  \
         prism recv --bind IP:PORT --peer-pub PUB_HEX [--output FILE.mp4|.mkv|.mov|.ts|.pxv] [--codec auto|...] [--key-file PATH]\n  \
         prism studio --cam name=CAM1,src=FILE|test[,drop=P] ... [--program OUT.mp4] [--record-dir DIR] [--multiview GRID.mp4] [--json]\n  \
         prism pack --input FILE.mp4|.y4m|.pxv --output FILE.pxv [--pix-format yuv422p|nv12] [--fps N] [--frames N]\n  \
         prism info FILE.pxv\n  \
         prism play FILE.pxv\n\n\
         Use --codec t4 --pix-format nv12 with send, recv or selftest for lossless 4:2:0."
    );
}

fn default_key_path() -> PathBuf {
    if let Ok(home) = std::env::var("HOME").or_else(|_| std::env::var("USERPROFILE")) {
        PathBuf::from(home)
            .join(".config")
            .join("prism")
            .join("identity.key")
    } else {
        PathBuf::from("prism-identity.key")
    }
}

fn resolve_key_path(opt: Option<&Path>) -> PathBuf {
    opt.map_or_else(default_key_path, Path::to_path_buf)
}

#[derive(Clone, Copy)]
enum ResolvedCodec {
    Hw(HwProfile),
    Sw(CodecKind),
}

impl ResolvedCodec {
    fn label(self) -> &'static str {
        match self {
            Self::Hw(HwProfile::HevcMain42210) => "hevc422 (hw)",
            Self::Hw(HwProfile::HevcMain) => "hevc (hw)",
            Self::Hw(HwProfile::HevcMain10) => "hevc10 (hw)",
            Self::Hw(HwProfile::H264High) => "h264 (hw)",
            Self::Hw(HwProfile::ProRes422) => "prores (hw)",
            Self::Sw(CodecKind::T4) => "t4 (software lossless)",
            Self::Sw(CodecKind::L3) => "l3 (software lossless)",
            Self::Sw(CodecKind::L2) => "l2 (software lossless)",
            Self::Sw(CodecKind::Raw) => "raw",
            Self::Sw(CodecKind::External { .. }) => "external",
        }
    }

    fn sdk_codec(self) -> CodecKind {
        match self {
            Self::Hw(p) => CodecKind::External {
                profile: p.prism_profile(),
                geometry_id: GeometryId::Standard,
                pixel_format: p.prism_pixel_format(),
                max_unit_bytes: max_strip_bytes(P2_DEFAULT_MTU_WIDTH, FecMode::StripXor) as u32,
            },
            Self::Sw(k) => k,
        }
    }
}

fn try_open_hw(
    profile: HwProfile,
    fps_num: u16,
    fps_den: u16,
    mbps: u32,
    gop: u32,
) -> Option<HwEncoder> {
    HwEncoder::new(HwEncoderConfig {
        width: 1920,
        height: 1080,
        fps_num,
        fps_den,
        profile,
        bitrate_bps: mbps.saturating_mul(1_000_000),
        keyframe_interval: gop,
        require_hardware: false,
    })
    .ok()
}

fn resolve_encoder(
    choice: CodecChoice,
    fps_num: u16,
    fps_den: u16,
    mbps: u32,
    gop: Option<u32>,
) -> Result<(ResolvedCodec, Option<HwEncoder>), String> {
    let gop = gop.unwrap_or(u32::from(fps_num));
    match choice {
        CodecChoice::Auto => {
            for p in [
                HwProfile::HevcMain42210,
                HwProfile::HevcMain,
                HwProfile::H264High,
            ] {
                if let Some(enc) = try_open_hw(p, fps_num, fps_den, mbps, gop) {
                    return Ok((ResolvedCodec::Hw(p), Some(enc)));
                }
            }
            Ok((ResolvedCodec::Sw(CodecKind::T4), None))
        }
        CodecChoice::Hevc | CodecChoice::Hevc422 | CodecChoice::Hevc10 | CodecChoice::H264 => {
            let profile = match choice {
                CodecChoice::Hevc => HwProfile::HevcMain,
                CodecChoice::Hevc422 => HwProfile::HevcMain42210,
                CodecChoice::Hevc10 => HwProfile::HevcMain10,
                _ => HwProfile::H264High,
            };
            let encoder = HwEncoder::new(HwEncoderConfig {
                width: 1920,
                height: 1080,
                fps_num,
                fps_den,
                profile,
                bitrate_bps: mbps.saturating_mul(1_000_000),
                keyframe_interval: gop,
                require_hardware: false,
            })
            .map_err(|e| e.to_string())?;
            Ok((ResolvedCodec::Hw(profile), Some(encoder)))
        }
        CodecChoice::T4 => Ok((ResolvedCodec::Sw(CodecKind::T4), None)),
        CodecChoice::L3 => Ok((ResolvedCodec::Sw(CodecKind::L3), None)),
        CodecChoice::L2 => Ok((ResolvedCodec::Sw(CodecKind::L2), None)),
        CodecChoice::Raw => Ok((ResolvedCodec::Sw(CodecKind::Raw), None)),
    }
}

/// Probes whether this machine can actually decode `profile` by encoding
/// one tiny frame and decoding it back. `HwDecoder::new` is lazy and
/// infallible, so construction alone proves nothing; an `Unsupported` or
/// codec error at either step means the profile is unavailable here.
fn probe_hw_decoder(profile: HwProfile) -> bool {
    let Ok(mut enc) = HwEncoder::new(HwEncoderConfig {
        width: 320,
        height: 240,
        fps_num: 30,
        fps_den: 1,
        profile,
        bitrate_bps: 1_000_000,
        keyframe_interval: 30,
        require_hardware: false,
    }) else {
        return false;
    };
    let Ok(frame) = VideoFrame::blank(320, 240, 0) else {
        return false;
    };
    let Ok(unit) = enc.encode_frame(&frame, true) else {
        return false;
    };
    #[cfg(target_os = "linux")]
    let Ok(mut decoder) = HwDecoder::with_dimensions(profile, frame.width, frame.height) else {
        return false;
    };
    #[cfg(not(target_os = "linux"))]
    let mut decoder = HwDecoder::new(profile);
    matches!(decoder.decode_annexb(&unit.data, unit.pts_90khz), Ok(Some(output))
        if output.width == frame.width && output.height == frame.height)
}

fn resolve_recv_codec(choice: CodecChoice) -> ResolvedCodec {
    match choice {
        // Mirror the sender's `auto` preference order (HEVC 4:2:2, then
        // H.264) gated on an actual decode probe, then the always-available
        // software lossless codec. Previously `auto` always selected HEVC
        // 4:2:2 even where that decoder does not exist.
        CodecChoice::Auto => {
            for p in [
                HwProfile::HevcMain42210,
                HwProfile::HevcMain,
                HwProfile::H264High,
            ] {
                if probe_hw_decoder(p) {
                    return ResolvedCodec::Hw(p);
                }
            }
            ResolvedCodec::Sw(CodecKind::T4)
        }
        CodecChoice::Hevc => ResolvedCodec::Hw(HwProfile::HevcMain),
        CodecChoice::Hevc422 => ResolvedCodec::Hw(HwProfile::HevcMain42210),
        CodecChoice::Hevc10 => ResolvedCodec::Hw(HwProfile::HevcMain10),
        CodecChoice::H264 => ResolvedCodec::Hw(HwProfile::H264High),
        CodecChoice::T4 => ResolvedCodec::Sw(CodecKind::T4),
        CodecChoice::L3 => ResolvedCodec::Sw(CodecKind::L3),
        CodecChoice::L2 => ResolvedCodec::Sw(CodecKind::L2),
        CodecChoice::Raw => ResolvedCodec::Sw(CodecKind::Raw),
    }
}

fn pace_frame(origin: Instant, idx: usize, fps_num: u16, fps_den: u16) {
    let target = Duration::from_nanos(
        (idx as u64) * 1_000_000_000 * u64::from(fps_den) / u64::from(fps_num),
    );
    while let Some(rem) = target.checked_sub(origin.elapsed()) {
        if let Some(sleep_dur) = rem.checked_sub(Duration::from_micros(150))
            && rem > Duration::from_micros(250)
        {
            thread::sleep(sleep_dur);
        } else {
            std::hint::spin_loop();
        }
    }
}

#[allow(clippy::cast_precision_loss)]
fn stats_ms(vals: &[u64]) -> (f64, f64, f64) {
    if vals.is_empty() {
        return (0.0, 0.0, 0.0);
    }
    let mut s = vals.to_vec();
    s.sort_unstable();
    (
        s[s.len() / 2] as f64 / 1e6,
        s[(s.len() * 95) / 100] as f64 / 1e6,
        s[(s.len() * 99) / 100] as f64 / 1e6,
    )
}

fn selftest_reference(
    frames: &[InputFrame],
    index: usize,
    format: VideoFormat,
) -> Result<Cow<'_, InputFrame>, String> {
    if let Some(frame) = frames.get(index) {
        Ok(Cow::Borrowed(frame))
    } else {
        synthetic_frame(index, format).map(Cow::Owned)
    }
}

fn select_pixel_format(opt: &Opts, pack: bool) -> Result<PixelFormat, String> {
    match opt.pix_format.as_deref() {
        None | Some("yuv422p") => Ok(PixelFormat::Yuv422p),
        Some("nv12") if pack || matches!(opt.codec, CodecChoice::T4) => Ok(PixelFormat::Nv12),
        Some("nv12") => Err("--pix-format nv12 requires --codec t4 for Prism streaming".to_owned()),
        Some(format) => Err(format!(
            "unsupported --pix-format '{format}'; use yuv422p or nv12"
        )),
    }
}

fn cmd_identity(args: &[String]) -> Result<ExitCode, String> {
    let action = args.first().map_or("show", String::as_str);
    let rest = if matches!(action, "show" | "init" | "path") {
        &args[1..]
    } else {
        args
    };
    let opt = parse_opts(rest)?;
    let path = resolve_key_path(opt.key_file.as_deref());
    match action {
        "path" => {
            println!("{}", path.display());
            Ok(ExitCode::SUCCESS)
        }
        "init" | "show" => {
            let id = KeyIdentity::load_or_generate(&path).map_err(|e| e.to_string())?;
            println!(
                "key file:    {}\npublic key:  {}\nfingerprint: {}",
                path.display(),
                id.public_hex(),
                id.fingerprint()
            );
            Ok(ExitCode::SUCCESS)
        }
        _ => Err(format!("unknown identity subcommand '{action}'")),
    }
}

fn cmd_pair(opt: &Opts) -> Result<ExitCode, String> {
    let peer_pub_hex = opt
        .peer_pub
        .as_deref()
        .ok_or("pair requires --peer-pub PUB_HEX")?;
    let peer_pub = parse_public_key_hex(peer_pub_hex).map_err(|e| e.to_string())?;
    let path = resolve_key_path(opt.key_file.as_deref());
    let id = KeyIdentity::load_or_generate(&path).map_err(|e| e.to_string())?;
    let code = identity::pairing_code(id.public_key(), peer_pub);
    println!("{code:06}");
    let Some(name) = opt.save.as_deref() else {
        if opt.confirm.is_some() {
            return Err("--confirm requires --save PEER_NAME".to_owned());
        }
        return Ok(ExitCode::SUCCESS);
    };
    let confirmed = opt
        .confirm
        .ok_or("--save requires --confirm CODE shown on the other device")?;
    if confirmed != code {
        return Err(format!(
            "confirmation code {confirmed:06} does not match {code:06}; nothing saved"
        ));
    }
    let peers_path = pairing::default_path(&path);
    pairing::save(
        &peers_path,
        &pairing::Peer {
            name: name.to_owned(),
            public_key: peer_pub,
        },
    )?;
    println!("saved peer '{name}' in {}", peers_path.display());
    Ok(ExitCode::SUCCESS)
}

fn cmd_pack(opt: &Opts) -> Result<ExitCode, String> {
    let inp = opt.input.as_deref().ok_or("pack requires --input FILE")?;
    let out_path = opt
        .output
        .as_deref()
        .ok_or("pack requires --output FILE.pxv")?;
    if !has_ext(out_path, "pxv") {
        return Err("pack output must use the .pxv extension".to_owned());
    }
    if std::fs::canonicalize(inp)
        .is_ok_and(|path| std::fs::canonicalize(out_path).is_ok_and(|output| path == output))
    {
        return Err("pack input and output must be different files".to_owned());
    }
    let pixel_format = select_pixel_format(opt, true)?;
    let hdr = if is_pxv_file(inp) || has_ext(inp, "pxv") {
        let mut reader = PxvReader::open(inp).map_err(|e| e.to_string())?;
        let mut format = reader.header().video_format();
        let from = format.pixel_format;
        format.pixel_format = pixel_format;
        if opt.fps_explicit {
            (format.fps_num, format.fps_den) = (opt.fps, 1);
        }
        let mut writer = PxvWriter::create_with_pixel_format(
            out_path,
            format.width,
            format.height,
            format.fps_num,
            format.fps_den,
            pixel_format,
        )
        .map_err(|e| e.to_string())?;
        let count = reader.header().frame_count as usize;
        for _ in 0..opt.frames.unwrap_or(count).min(count) {
            let frame = reader
                .read_frame_buffer()
                .map_err(|e| e.to_string())?
                .ok_or("missing PXV frame")?;
            let frame = if from == pixel_format {
                frame
            } else {
                convert_pxv_frame(&frame, format)?
            };
            writer
                .write_frame_buffer(&frame)
                .map_err(|e| e.to_string())?;
        }
        writer.finish().map_err(|e| e.to_string())?
    } else {
        let (fps_num, fps_den) = if opt.fps_explicit {
            (opt.fps, 1)
        } else {
            probe_fps(inp)?
        };
        let format = format_1080p(pixel_format, fps_num, fps_den);
        let mut source = FfmpegReader::spawn(inp, format, opt.frames)?;
        let mut writer = PxvWriter::create_with_pixel_format(
            out_path,
            format.width,
            format.height,
            fps_num,
            fps_den,
            pixel_format,
        )
        .map_err(|e| e.to_string())?;
        while let Some((pts, bytes)) = source.next_raw_frame()? {
            writer
                .write_raw_frame(pts, bytes)
                .map_err(|e| e.to_string())?;
        }
        source.finish()?;
        writer.finish().map_err(|e| e.to_string())?
    };
    println!(
        "packed {out_path} | {}x{} {} @ {}/{} fps | {} frames ({:.2} s)",
        hdr.width,
        hdr.height,
        pixel_format_name(hdr.pixfmt),
        hdr.fps_num,
        hdr.fps_den,
        hdr.frame_count,
        hdr.duration_secs()
    );
    Ok(ExitCode::SUCCESS)
}

fn cmd_info(path: &str) -> Result<ExitCode, String> {
    let reader = PxvReader::open(path).map_err(|e| e.to_string())?;
    let hdr = reader.header();
    let bytes = hdr.expected_file_len().unwrap_or(0);
    #[allow(clippy::cast_precision_loss)]
    let mib = bytes as f64 / 1_048_576.0;
    let format = match hdr.pixfmt {
        PixelFormat::Nv12 => "nv12 8-bit 4:2:0",
        _ => "yuv422p 8-bit planar",
    };
    println!(
        "file:        {path}\nformat:      PXV{} ({format})\nresolution:  {}x{}\nfps:         {}/{} ({:.3})\nframes:      {}\nduration:    {:.3} s\nfile_size:   {bytes} bytes ({mib:.2} MiB)",
        hdr.version,
        hdr.width,
        hdr.height,
        hdr.fps_num,
        hdr.fps_den,
        hdr.fps(),
        hdr.frame_count,
        hdr.duration_secs(),
    );
    Ok(ExitCode::SUCCESS)
}

fn cmd_play(path: &str) -> Result<ExitCode, String> {
    let mut reader = PxvReader::open(path).map_err(|e| e.to_string())?;
    let hdr = reader.header();
    let size = format!("{}x{}", hdr.width, hdr.height);
    let rate = format!("{}/{}", hdr.fps_num, hdr.fps_den);
    let mut child = Command::new("ffplay")
        .args([
            "-f",
            "rawvideo",
            "-pixel_format",
            pixel_format_name(hdr.pixfmt),
            "-video_size",
            &size,
            "-framerate",
            &rate,
            "-window_title",
            path,
            "-i",
            "pipe:0",
        ])
        .stdin(Stdio::piped())
        .spawn()
        .map_err(|e| format!("failed launching ffplay: {e}"))?;
    let mut stdin = child.stdin.take().ok_or("failed opening ffplay stdin")?;
    while let Some(frame) = reader.read_frame_buffer().map_err(|e| e.to_string())? {
        if stdin.write_all(frame.as_bytes()).is_err() {
            break;
        }
    }
    drop(stdin);
    let _ = child.wait();
    Ok(ExitCode::SUCCESS)
}

fn configure_rate_control(
    tx: &mut Sender,
    codec: ResolvedCodec,
    opt: &Opts,
    fps_num: u16,
    fps_den: u16,
) -> Result<(), String> {
    if !opt.adaptive {
        return Ok(());
    }
    if !cfg!(any(target_os = "macos", target_os = "linux"))
        || !matches!(
            codec,
            ResolvedCodec::Hw(
                HwProfile::H264High
                    | HwProfile::HevcMain
                    | HwProfile::HevcMain10
                    | HwProfile::HevcMain42210
            )
        )
    {
        return Err(
            "--adaptive requires an H.264 or HEVC encoder with live bitrate control".to_owned(),
        );
    }
    tx.enable_rate_control(RateControlConfig {
        min_mbps: (opt.mbps / 4).max(1),
        target_mbps: opt.mbps,
        max_mbps: opt.mbps,
        latency_budget: Duration::from_nanos(
            1_000_000_000 * u64::from(fps_den) / u64::from(fps_num),
        ),
    })
    .map_err(|e| e.to_string())
}

fn prepare_hardware_frame(tx: &mut Sender, enc: &mut HwEncoder) -> Result<bool, String> {
    let idr = tx.prepare_access_unit().map_err(|e| e.to_string())?;
    apply_encoder_rate(tx, enc)?;
    Ok(idr)
}

fn apply_encoder_rate(tx: &Sender, enc: &mut HwEncoder) -> Result<(), String> {
    if let Some(rate) = tx.rate_recommendation() {
        enc.set_bitrate_bps(rate.bitrate_mbps.saturating_mul(1_000_000))
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn bind_receiver(
    cfg: StreamConfig,
    pixel_format: PixelFormat,
) -> prism_sdk::Result<prism_sdk::BoundReceiver> {
    if pixel_format == PixelFormat::Nv12 {
        Receiver::bind_with_pixel_format(cfg, pixel_format)
    } else {
        Receiver::bind(cfg)
    }
}

fn connect_sender(cfg: StreamConfig, pixel_format: PixelFormat) -> prism_sdk::Result<Sender> {
    if pixel_format == PixelFormat::Nv12 {
        Sender::connect_with_pixel_format(cfg, pixel_format)
    } else {
        Sender::connect(cfg)
    }
}

fn send_software_frame(
    tx: &mut Sender,
    frame: &InputFrame,
) -> prism_sdk::Result<prism_sdk::SendFrameReport> {
    match frame {
        InputFrame::Planar(frame) => tx.send_frame(frame),
        InputFrame::Nv12(frame) => tx.send_frame_buffer(frame),
    }
}

struct SoftwareFrame {
    id: u32,
    complete: bool,
    first_strip_at: Option<Instant>,
    frame: InputFrame,
}

impl SoftwareFrame {
    fn from_received<F>(
        received: prism_sdk::ReceivedFrame<F>,
        wrap: impl FnOnce(F) -> InputFrame,
    ) -> Self {
        Self {
            id: received.frame_id,
            complete: received.is_complete(),
            first_strip_at: received.first_strip_at,
            frame: wrap(received.frame),
        }
    }
}

fn recv_software_frame(
    rx: &mut Receiver,
    pixel_format: PixelFormat,
    timeout_ms: u32,
) -> prism_sdk::Result<Option<SoftwareFrame>> {
    if pixel_format == PixelFormat::Nv12 {
        rx.recv_frame_buffer(timeout_ms)
            .map(|received| received.map(|r| SoftwareFrame::from_received(r, InputFrame::Nv12)))
    } else {
        rx.recv_frame(timeout_ms)
            .map(|received| received.map(|r| SoftwareFrame::from_received(r, InputFrame::Planar)))
    }
}

fn cmd_selftest(opt: &Opts) -> Result<ExitCode, String> {
    let pixel_format = select_pixel_format(opt, false)?;
    let mut src = FrameSource::open_with_pixel_format(
        opt.input.as_deref(),
        opt.fps,
        opt.fps_explicit,
        opt.frames,
        pixel_format,
    )?;
    let (fps_num, fps_den) = src.fps();
    let format = format_1080p(pixel_format, fps_num, fps_den);
    let (resolved, mut hw_enc) = resolve_encoder(opt.codec, fps_num, fps_den, opt.mbps, opt.gop)?;
    let mut frames = Vec::new();
    let (num_frames, mut synthetic) = if let FrameSource::Synthetic { limit, .. } = src {
        // The receiver can regenerate these pixels by index, even after a loss.
        (limit, Some(src))
    } else {
        while let Some(frame) = src.next_input()? {
            frames.push(frame);
        }
        src.finish()?;
        if frames.is_empty() {
            return Err("no input frames available".to_owned());
        }
        (frames.len(), None)
    };
    let frames = Arc::new(frames);
    let suite = CipherSuite::from_u8(opt.suite).ok_or("suite must be 1..=4")?;
    if suite.uses_psk() {
        return Err("selftest currently supports suites 1 and 2 (Noise IK)".to_owned());
    }
    let fec = FecMode::BurstXor {
        group_size: BurstGroupSize::G8,
        interleaved: true,
    };

    let tx_id = KeyIdentity::generate().map_err(|e| e.to_string())?;
    let rx_id = KeyIdentity::generate().map_err(|e| e.to_string())?;
    let (tx_pub, rx_pub) = (tx_id.public_key(), rx_id.public_key());
    let lo = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0);
    let mut rx_cfg = StreamConfig::default_1080p60(lo, rx_id, tx_pub, resolved.sdk_codec());
    rx_cfg.fec = fec;
    rx_cfg.suite = suite;
    rx_cfg.fps_num = fps_num;
    rx_cfg.fps_den = fps_den;
    let bound = bind_receiver(rx_cfg, pixel_format).map_err(|e| e.to_string())?;
    let rx_addr = SocketAddr::new(
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        bound.local_port().map_err(|e| e.to_string())?,
    );

    let mut tx_cfg = StreamConfig::default_1080p60(lo, tx_id, rx_pub, resolved.sdk_codec());
    tx_cfg.peer_addr = Some(rx_addr);
    tx_cfg.fec = fec;
    tx_cfg.suite = suite;
    tx_cfg.fps_num = fps_num;
    tx_cfg.fps_den = fps_den;
    tx_cfg.drop_rate = opt.drop_rate;

    let origin = Instant::now();
    let start_ns: Arc<Vec<AtomicU64>> =
        Arc::new((0..num_frames).map(|_| AtomicU64::new(0)).collect());
    let rx_starts = Arc::clone(&start_ns);
    let rx_refs = Arc::clone(&frames);
    let remux_path = opt.remux.clone();

    let rx_handle = thread::spawn(move || -> Result<_, String> {
        let mut rx = bound.accept().map_err(|e| e.to_string())?;
        let mut complete_frames = 0usize;
        let mut pixel_errors = 0usize;
        let mut pts_errors = 0usize;
        let mut e2e_ns = Vec::with_capacity(num_frames);
        let mut first_strip_ns = Vec::with_capacity(num_frames);
        let mut psnr: [Vec<f64>; 3] = std::array::from_fn(|_| Vec::with_capacity(num_frames));
        match resolved {
            ResolvedCodec::Hw(profile) => {
                let mut dec =
                    (!matches!(profile, HwProfile::ProRes422)).then(|| HwDecoder::new(profile));
                let mut remux = match remux_path.as_deref() {
                    Some(p) => Some(RemuxPipe::spawn(p, profile, fps_num, fps_den)?),
                    None => None,
                };
                loop {
                    match rx.recv_access_unit(400) {
                        Ok(Some(au)) => {
                            let fidx = au.frame_id as usize;
                            if fidx >= num_frames {
                                continue;
                            }
                            if let Some(r) = remux.as_mut() {
                                r.write(&au.payload, &AtomicBool::new(false))?;
                            }
                            if let Some(d) = dec.as_mut() {
                                let decoded = d.decode_annexb(&au.payload, au.pts_90khz);
                                rx.finish_access_unit(au, matches!(decoded, Ok(Some(_))))
                                    .map_err(|e| e.to_string())?;
                                if let Ok(Some(frame)) = decoded {
                                    complete_frames += 1;
                                    let now_ns = u64::try_from(origin.elapsed().as_nanos())
                                        .unwrap_or(u64::MAX);
                                    let s_ns = rx_starts[fidx].load(Ordering::Acquire);
                                    if s_ns > 0 && now_ns >= s_ns {
                                        e2e_ns.push(now_ns - s_ns);
                                    }
                                    let reference = selftest_reference(&rx_refs, fidx, format)?;
                                    let InputFrame::Planar(reference) = reference.as_ref() else {
                                        return Err(
                                            "hardware selftest expected planar input".to_owned()
                                        );
                                    };
                                    let (py, pu, pv, _) = frame.quality_against(reference);
                                    for (plane, sample) in psnr.iter_mut().zip([py, pu, pv]) {
                                        if sample.is_finite() {
                                            plane.push(sample);
                                        }
                                    }
                                }
                            } else {
                                complete_frames += 1;
                                rx.recycle_access_unit(au);
                            }
                        }
                        Ok(None) => {}
                        Err(prism_sdk::SdkError::Closed) => break,
                        Err(e) => return Err(e.to_string()),
                    }
                }
                if let Some(r) = remux {
                    r.finish(&AtomicBool::new(false))?;
                }
            }
            ResolvedCodec::Sw(_) => loop {
                match recv_software_frame(&mut rx, pixel_format, 400) {
                    Ok(Some(SoftwareFrame {
                        id,
                        complete,
                        first_strip_at,
                        frame,
                    })) => {
                        let fidx = id as usize;
                        if fidx >= num_frames {
                            continue;
                        }
                        if complete {
                            complete_frames += 1;
                            let now_ns =
                                u64::try_from(origin.elapsed().as_nanos()).unwrap_or(u64::MAX);
                            let s_ns = rx_starts[fidx].load(Ordering::Acquire);
                            if s_ns > 0 && now_ns >= s_ns {
                                e2e_ns.push(now_ns - s_ns);
                                if let Some(strip_at) = first_strip_at {
                                    let strip_ns =
                                        u64::try_from(strip_at.duration_since(origin).as_nanos())
                                            .unwrap_or(u64::MAX);
                                    if let Some(latency) = strip_ns.checked_sub(s_ns) {
                                        first_strip_ns.push(latency);
                                    }
                                }
                            }
                            let reference = selftest_reference(&rx_refs, fidx, format)?;
                            pts_errors += usize::from(frame.pts_90khz() != reference.pts_90khz());
                            match (frame, reference.as_ref()) {
                                (InputFrame::Planar(frame), InputFrame::Planar(reference)) => {
                                    let (py, pu, pv, errs) = frame.quality_against(reference);
                                    pixel_errors += errs;
                                    for (plane, sample) in psnr.iter_mut().zip([py, pu, pv]) {
                                        if sample.is_finite() {
                                            plane.push(sample);
                                        }
                                    }
                                }
                                (InputFrame::Nv12(frame), InputFrame::Nv12(reference)) => {
                                    let (actual, expected) =
                                        (frame.as_bytes(), reference.as_bytes());
                                    if actual != expected {
                                        pixel_errors += actual
                                            .iter()
                                            .zip(expected)
                                            .filter(|(a, b)| a != b)
                                            .count();
                                    }
                                }
                                _ => return Err("received an unexpected pixel format".to_owned()),
                            }
                        }
                    }
                    Ok(None) => {}
                    Err(prism_sdk::SdkError::Closed) => break,
                    Err(e) => return Err(e.to_string()),
                }
            },
        }
        let st = rx.stats();
        rx.close();
        Ok((
            complete_frames,
            pixel_errors,
            pts_errors,
            e2e_ns,
            first_strip_ns,
            psnr,
            st,
        ))
    });

    let mut tx = connect_sender(tx_cfg, pixel_format).map_err(|e| e.to_string())?;
    configure_rate_control(&mut tx, resolved, opt, fps_num, fps_den)?;
    let stream_t0 = Instant::now();
    for idx in 0..num_frames {
        let frame = match synthetic.as_mut() {
            Some(source) => Cow::Owned(source.next_input()?.ok_or("missing synthetic frame")?),
            None => Cow::Borrowed(&frames[idx]),
        };
        pace_frame(stream_t0, idx, fps_num, fps_den);
        let t_ns = u64::try_from(origin.elapsed().as_nanos()).unwrap_or(u64::MAX);
        start_ns[idx].store(t_ns, Ordering::Release);
        let send_res = if let Some(enc) = hw_enc.as_mut() {
            let InputFrame::Planar(frame) = frame.as_ref() else {
                return Err("hardware selftest expected planar input".to_owned());
            };
            let force_idr = match tx.prepare_access_unit() {
                Ok(force_idr) => force_idr,
                Err(prism_sdk::SdkError::Closed) => break,
                Err(error) => return Err(error.to_string()),
            };
            apply_encoder_rate(&tx, enc)?;
            let unit = enc
                .encode_frame(frame, force_idr)
                .map_err(|e| e.to_string())?;
            tx.send_access_unit(&unit.data, unit.pts_90khz, unit.is_idr)
        } else {
            send_software_frame(&mut tx, &frame)
        };
        match send_res {
            Ok(_) => {}
            Err(prism_sdk::SdkError::Closed) => break,
            Err(e) => return Err(e.to_string()),
        }
    }
    let elapsed = stream_t0.elapsed();
    let tx_st = tx.stats();
    let net_st = tx.network_stats();
    let final_rate = tx.rate_recommendation();
    tx.close();

    let (complete_frames, pixel_errors, pts_errors, e2e_ns, first_strip_ns, psnr, rx_st) =
        rx_handle
            .join()
            .map_err(|_| "receiver thread panicked".to_owned())??;
    let wire_ipv4 = tx_st.wire_payload_bytes + tx_st.packets_sent * 28;
    #[allow(clippy::cast_precision_loss)]
    let wire_mbps = wire_ipv4 as f64 * 8.0
        / (num_frames as f64 / (f64::from(fps_num) / f64::from(fps_den)))
        / 1e6;
    let (e2e_med, e2e_p95, e2e_p99) = stats_ms(&e2e_ns);
    let frame_budget_ns = 1_000_000_000 * u64::from(fps_den) / u64::from(fps_num);
    let e2e_deadline_misses =
        num_frames - e2e_ns.iter().filter(|&&ns| ns <= frame_budget_ns).count();
    #[allow(clippy::cast_precision_loss)]
    let [avg_psnr_y, avg_psnr_u, avg_psnr_v] = psnr
        .map(|plane| (!plane.is_empty()).then(|| plane.iter().sum::<f64>() / plane.len() as f64));
    #[allow(clippy::cast_precision_loss)]
    let delivered_fps = complete_frames as f64 / elapsed.as_secs_f64();
    let passed = complete_frames == num_frames && pixel_errors == 0 && pts_errors == 0;

    if opt.json {
        let (first_strip_med, first_strip_p95, first_strip_p99) = stats_ms(&first_strip_ns);
        let first_strip_sampled = !first_strip_ns.is_empty();
        println!(
            "{}",
            json!({
                "passed": passed,
                "codec": resolved.label(),
                "pixel_format": pixel_format_name(pixel_format),
                "fps_num": fps_num,
                "fps_den": fps_den,
                "frames_requested": num_frames,
                "frames_sent": tx_st.frames_sent,
                "frames_complete": complete_frames,
                "pixel_errors": pixel_errors,
                "pts_errors": pts_errors,
                "drop_rate": opt.drop_rate,
                "packets_sent": tx_st.packets_sent,
                "packets_dropped": tx_st.packets_dropped,
                "strips_repaired": rx_st.strips_repaired,
                "wire_ipv4_mbps": wire_mbps,
                "coded_bytes_sent": tx_st.coded_bytes,
                "strips_sent": tx_st.strips_sent,
                "strips_completed": rx_st.strips_completed,
                "datagrams_received": rx_st.datagrams_received,
                "e2e_ms_med": e2e_med,
                "e2e_ms_p95": e2e_p95,
                "e2e_ms_p99": e2e_p99,
                "first_strip_samples": first_strip_ns.len(),
                "first_strip_ms_med": first_strip_sampled.then_some(first_strip_med),
                "first_strip_ms_p95": first_strip_sampled.then_some(first_strip_p95),
                "first_strip_ms_p99": first_strip_sampled.then_some(first_strip_p99),
                "psnr_y_db": avg_psnr_y,
                "psnr_u_db": avg_psnr_u,
                "psnr_v_db": avg_psnr_v,
                "delivered_fps": delivered_fps,
                "send_deadline_misses": net_st.deadline_misses,
                "e2e_deadline_misses": e2e_deadline_misses,
                "expired_strips": rx_st.strips_expired,
                "recommended_mbps": final_rate.map(|rate| rate.bitrate_mbps),
            })
        );
    } else {
        let psnr_txt = avg_psnr_y.map_or_else(|| "lossless".to_owned(), |v| format!("{v:.2} dB"));
        println!(
            "Prism selftest [{}]\n\
             Codec:    {}\n\
             Frames:   {complete_frames}/{num_frames} complete | pixel errors: {pixel_errors} | PTS errors: {pts_errors}\n\
             Network:  {wire_mbps:.2} Mbps | pkts {} (dropped {}) | FEC repaired {}\n\
             Latency:  median {e2e_med:.2} ms | p95 {e2e_p95:.2} ms\n\
             Quality:  Y PSNR {psnr_txt}",
            if passed { "PASS" } else { "FAIL" },
            resolved.label(),
            tx_st.packets_sent,
            tx_st.packets_dropped,
            rx_st.strips_repaired,
        );
    }

    Ok(if passed {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

/// Resolves the peer's public key from `--peer-pub` or `--to/--from NAME`
/// (the saved pairing file), plus `--peer` when an address is known.
fn resolve_peer(opt: &Opts) -> Result<(Option<SocketAddr>, String), String> {
    if let Some(name) = opt.to.as_deref()
        && opt.peer.is_none()
    {
        let peers = pairing::load(&peers_path(opt))?;
        let daemon = mdns_sd::ServiceDaemon::new().map_err(|e| format!("starting mDNS: {e}"))?;
        let found = discovery::discover(&daemon, Duration::from_secs(2));
        let _ = daemon.shutdown();
        let (address, key) = select_discovered_destination(name, &found?, &peers)?;
        return Ok((Some(address), key));
    }
    if let Some(name) = opt.to.as_deref().or(opt.from.as_deref()) {
        let peers = pairing::load(&peers_path(opt))?;
        let p = pairing::find(&peers, name).ok_or_else(|| {
            format!(
                "no saved pairing named '{name}'; run: prism pair --save {name} --peer-pub PUB_HEX --confirm CODE"
            )
        })?;
        return Ok((opt.peer, p.public_hex()));
    }
    let pub_hex = opt
        .peer_pub
        .as_deref()
        .ok_or("requires --peer-pub PUB_HEX (or --to/--from NAME)")?
        .to_owned();
    Ok((opt.peer, pub_hex))
}

fn select_discovered_destination(
    name: &str,
    advertisements: &[discovery::Advertisement],
    peers: &[pairing::Peer],
) -> Result<(SocketAddr, String), String> {
    let mut matches = advertisements.iter().filter(|ad| ad.name == name);
    let first = matches
        .next()
        .ok_or_else(|| format!("receiver '{name}' was not discovered; pass --peer IP:PORT"))?;
    if matches.any(|ad| ad.addr != first.addr || ad.fingerprint != first.fingerprint) {
        return Err(format!(
            "multiple receivers named '{name}'; pass --peer IP:PORT"
        ));
    }
    let fingerprint = first
        .fingerprint
        .as_ref()
        .ok_or_else(|| format!("receiver '{name}' did not advertise a fingerprint"))?;
    let mut matching_peers = peers
        .iter()
        .filter(|peer| &peer.fingerprint() == fingerprint);
    let peer = matching_peers
        .next()
        .ok_or_else(|| format!("receiver '{name}' is not paired; run prism pair first"))?;
    if matching_peers.next().is_some() {
        return Err(format!("multiple saved peers match receiver '{name}'"));
    }
    Ok((first.addr, peer.public_hex()))
}

fn cmd_send(opt: &Opts) -> Result<ExitCode, String> {
    let pixel_format = select_pixel_format(opt, false)?;
    let mut src = FrameSource::open_with_pixel_format(
        opt.input.as_deref(),
        opt.fps,
        opt.fps_explicit,
        opt.frames,
        pixel_format,
    )?;
    let (peer, peer_pub_hex) = resolve_peer(opt)?;
    let peer = peer.ok_or("send requires --peer IP:PORT")?;
    let peer_pub = parse_public_key_hex(&peer_pub_hex).map_err(|e| e.to_string())?;
    let id = KeyIdentity::load_or_generate(resolve_key_path(opt.key_file.as_deref()))
        .map_err(|e| e.to_string())?;
    let (fps_num, fps_den) = src.fps();
    let (resolved, mut hw_enc) = resolve_encoder(opt.codec, fps_num, fps_den, opt.mbps, opt.gop)?;
    let bind = opt
        .bind
        .unwrap_or_else(|| SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0));
    let mut cfg = StreamConfig::default_1080p60(bind, id, peer_pub, resolved.sdk_codec());
    cfg.peer_addr = Some(peer);
    cfg.fps_num = fps_num;
    cfg.fps_den = fps_den;
    cfg.drop_rate = opt.drop_rate;

    println!("sending {} to {peer}...", resolved.label());
    let mut tx = connect_sender(cfg, pixel_format).map_err(|e| e.to_string())?;
    configure_rate_control(&mut tx, resolved, opt, fps_num, fps_den)?;
    let t0 = Instant::now();
    let mut last_report = Instant::now();
    let mut idx = 0usize;
    while let Some(frame) = src.next_input()? {
        pace_frame(t0, idx, fps_num, fps_den);
        if let Some(enc) = hw_enc.as_mut() {
            let InputFrame::Planar(frame) = &frame else {
                return Err("hardware sender expected planar input".to_owned());
            };
            let force_idr = prepare_hardware_frame(&mut tx, enc)?;
            let unit = enc
                .encode_frame(frame, force_idr)
                .map_err(|e| e.to_string())?;
            tx.send_access_unit(&unit.data, unit.pts_90khz, unit.is_idr)
                .map_err(|e| e.to_string())?;
        } else {
            send_software_frame(&mut tx, &frame).map_err(|e| e.to_string())?;
        }
        idx += 1;
        if last_report.elapsed() >= Duration::from_secs(1) {
            let st = tx.stats();
            println!(
                "[LIVE TX] frames={} | pkts={} | dropped={} | fb_rx={}",
                st.frames_sent, st.packets_sent, st.packets_dropped, st.feedback_received
            );
            last_report = Instant::now();
        }
    }
    src.finish()?;
    let st = tx.stats();
    tx.close();
    println!(
        "done: sent {} frames ({} pkts, {} dropped)",
        st.frames_sent, st.packets_sent, st.packets_dropped
    );
    Ok(ExitCode::SUCCESS)
}

fn recv_bind(opt: &Opts) -> SocketAddr {
    opt.bind
        .unwrap_or_else(|| SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 5290))
}

fn cmd_recv(opt: &Opts) -> Result<ExitCode, String> {
    interrupt::run("receiver", |cancelled| recv(opt, cancelled))
}

fn recv(opt: &Opts, cancelled: &AtomicBool) -> Result<ExitCode, String> {
    let pixel_format = select_pixel_format(opt, false)?;
    let bind = recv_bind(opt);
    let (_, peer_pub_hex) = resolve_peer(opt)?;
    let peer_pub = parse_public_key_hex(&peer_pub_hex).map_err(|e| e.to_string())?;
    let key_path = resolve_key_path(opt.key_file.as_deref());
    let id = KeyIdentity::load_or_generate(&key_path).map_err(|e| e.to_string())?;
    let fingerprint = id.fingerprint();
    println!("local fingerprint: {fingerprint}");
    let resolved = resolve_recv_codec(opt.codec);
    let mut cfg = StreamConfig::default_1080p60(bind, id, peer_pub, resolved.sdk_codec());
    cfg.fps_num = opt.fps;

    let bound = bind_receiver(cfg, pixel_format).map_err(|e| e.to_string())?;
    let port = bound.local_port().map_err(|e| e.to_string())?;
    println!("listening on {}", SocketAddr::new(bind.ip(), port));
    // Publish only after binding so the advertised port is available.
    let _advertised = match opt.advertise.as_deref() {
        Some(name) => {
            let registration =
                discovery::advertise(name, SocketAddr::new(bind.ip(), port), &fingerprint)?;
            println!("advertising '{name}' on port {port} over DNS-SD");
            Some(registration)
        }
        None => None,
    };
    let mut rx = bound
        .accept_interruptible(cancelled)
        .map_err(|e| e.to_string())?;
    println!("connected ({}); receiving...", resolved.label());
    let mut got = 0u64;
    let mut last_report = Instant::now();
    let mut last_frame = Instant::now();

    match resolved {
        ResolvedCodec::Hw(profile) => {
            let mut remux = match opt.output.as_deref() {
                Some(p) => Some(RemuxPipe::spawn(p, profile, opt.fps, 1)?),
                None => None,
            };
            while !cancelled.load(Ordering::Relaxed) {
                if opt.frames.is_some_and(|lim| got >= lim as u64) {
                    break;
                }
                match rx.recv_access_unit(100) {
                    Ok(Some(au)) => {
                        last_frame = Instant::now();
                        got += 1;
                        if let Some(r) = remux.as_mut() {
                            r.write(&au.payload, cancelled)?;
                        }
                        let _ = rx.finish_access_unit(au, true);
                    }
                    Ok(None) if got > 0 && last_frame.elapsed() >= Duration::from_secs(3) => break,
                    Ok(None) => {}
                    Err(prism_sdk::SdkError::Closed) => break,
                    Err(e) => return Err(e.to_string()),
                }
                if last_report.elapsed() >= Duration::from_secs(1) {
                    let st = rx.stats();
                    println!("[LIVE RX] frames={got} | repaired={}", st.strips_repaired);
                    last_report = Instant::now();
                }
            }
            if let Some(r) = remux {
                r.finish(cancelled)?;
            }
        }
        ResolvedCodec::Sw(_) => {
            let mut sink = match opt.output.as_deref() {
                Some(p) => Some(VideoSink::create_with_pixel_format(
                    p,
                    1920,
                    1080,
                    opt.fps,
                    1,
                    pixel_format,
                )?),
                None => None,
            };
            while !cancelled.load(Ordering::Relaxed) {
                if opt.frames.is_some_and(|lim| got >= lim as u64) {
                    break;
                }
                match recv_software_frame(&mut rx, pixel_format, 100) {
                    Ok(Some(SoftwareFrame { frame, .. })) => {
                        last_frame = Instant::now();
                        got += 1;
                        if let Some(out) = sink.as_mut() {
                            match frame {
                                InputFrame::Planar(frame) => {
                                    out.write_frame_interruptible(&frame, cancelled)?;
                                }
                                InputFrame::Nv12(frame) => {
                                    out.write_buffer_interruptible(&frame, cancelled)?;
                                }
                            }
                        }
                    }
                    Ok(None) if got > 0 && last_frame.elapsed() >= Duration::from_secs(3) => break,
                    Ok(None) => {}
                    Err(prism_sdk::SdkError::Closed) => break,
                    Err(e) => return Err(e.to_string()),
                }
                if last_report.elapsed() >= Duration::from_secs(1) {
                    let st = rx.stats();
                    println!("[LIVE RX] frames={got} | repaired={}", st.strips_repaired);
                    last_report = Instant::now();
                }
            }
            if let Some(out) = sink {
                out.finish_interruptible(cancelled)?;
            }
        }
    }
    let st = rx.stats();
    rx.close();
    println!(
        "received {got} frames | FEC repaired={}",
        st.strips_repaired
    );
    if let Some(limit) = opt.frames
        && got < limit as u64
    {
        eprintln!("error: received {got} of {limit} requested frames");
    }
    Ok(recv_exit(got, opt.frames))
}

/// Quotes a string as a JSON string literal.
fn json_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            c if (c as u32) < 0x20 => {
                use std::fmt::Write as _;
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn peers_path(opt: &Opts) -> std::path::PathBuf {
    pairing::default_path(&resolve_key_path(opt.key_file.as_deref()))
}

fn cmd_discover(args: &[String]) -> Result<ExitCode, String> {
    let opt = parse_opts(args)?;
    let daemon = mdns_sd::ServiceDaemon::new().map_err(|e| format!("starting mDNS: {e}"))?;
    let secs = u64::from(opt.latency_ms.unwrap_or(2000)) / 1000;
    let found = discovery::discover(&daemon, Duration::from_secs(secs.max(1)))?;
    let _ = daemon.shutdown();
    let peers = pairing::load(&peers_path(&opt))?;
    if found.is_empty() {
        println!("no Prism receivers answered on the LAN");
        println!("start one with: prism recv --bind 0.0.0.0:5290 --advertise NAME ...");
        println!("or connect by address with --peer IP:PORT");
        return Ok(ExitCode::SUCCESS);
    }
    for ad in found {
        let paired = ad
            .fingerprint
            .as_ref()
            .and_then(|fp| peers.iter().find(|p| &p.fingerprint() == fp))
            .map_or_else(
                || "not paired".to_owned(),
                |p| format!("paired as '{}'", p.name),
            );
        println!(
            "{:<20} {:<22} {:<24} {paired}",
            ad.name,
            ad.addr.to_string(),
            ad.fingerprint.unwrap_or_else(|| "-".to_owned())
        );
    }
    Ok(ExitCode::SUCCESS)
}

fn cmd_doctor(args: &[String]) -> Result<ExitCode, String> {
    let opt = parse_opts(args)?;
    let ffmpeg = opt.ffmpeg.clone().unwrap_or_else(|| "ffmpeg".to_owned());
    let mut checks: Vec<(&str, bool, String)> = Vec::new();
    let identity_path = resolve_key_path(opt.key_file.as_deref());
    match KeyIdentity::load(&identity_path) {
        Ok(id) => checks.push((
            "identity",
            true,
            format!("{} ({})", id.fingerprint(), identity_path.display()),
        )),
        Err(_) => checks.push((
            "identity",
            false,
            format!(
                "none at {}; run: prism identity init",
                identity_path.display()
            ),
        )),
    }
    let peers = pairing::load(&peers_path(&opt))?;
    checks.push(("paired peers", true, format!("{} saved", peers.len())));
    checks.extend(crate::ffmpeg::bridge_checks(&ffmpeg)?);
    let v4 = discovery::local_ipv4();
    checks.push((
        "LAN address",
        v4.is_some(),
        v4.map_or_else(|| "no IPv4 interface".to_owned(), |ip| ip.to_string()),
    ));
    if opt.json {
        let items: Vec<String> = checks
            .iter()
            .map(|(name, ok, detail)| {
                format!(
                    "{{\"check\":{},\"ok\":{ok},\"detail\":{}}}",
                    json_str(name),
                    json_str(detail)
                )
            })
            .collect();
        println!("{{\"checks\":[{}]}}", items.join(","));
    } else {
        for (name, ok, detail) in &checks {
            println!(
                "{:<14} {:<5} {detail}",
                name,
                if *ok { "ok" } else { "FAIL" }
            );
        }
    }
    let failed = checks.iter().any(|(_, ok, _)| !ok);
    Ok(if failed {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    })
}

fn cmd_bridge(args: &[String]) -> Result<ExitCode, String> {
    let (direction, rest) = match args.first().map(String::as_str) {
        Some("ingest") => (bridge::Direction::Ingest, &args[1..]),
        Some("export") => (bridge::Direction::Export, &args[1..]),
        _ => return Err("bridge requires ingest or export".to_owned()),
    };
    let opt = parse_opts(rest)?;
    let url = opt
        .url
        .clone()
        .ok_or("bridge requires --url srt://... or rtp://...")?;
    // Export reaches an external tool, so it must be SRT or RTP; ingest reads
    // whatever FFmpeg can open, with RTP taking the depacketizing path.
    let edge = if url.starts_with("srt") {
        bridge::Edge::Srt
    } else if url.starts_with("rtp") || direction == bridge::Direction::Export {
        bridge::Edge::Rtp
    } else {
        bridge::Edge::Srt
    };
    if direction == bridge::Direction::Export
        && edge == bridge::Edge::Rtp
        && !url.starts_with("rtp")
    {
        return Err("--url must be srt:// or rtp:// when exporting".to_owned());
    }
    let peer = opt.peer.ok_or("bridge requires --peer IP:PORT")?;
    let peer_pub_hex = opt
        .peer_pub
        .as_deref()
        .ok_or("bridge requires --peer-pub PUB_HEX")?;
    let peer_public_key = parse_public_key_hex(peer_pub_hex).map_err(|e| e.to_string())?;
    let identity = KeyIdentity::load_or_generate(resolve_key_path(opt.key_file.as_deref()))
        .map_err(|e| e.to_string())?;
    let cfg = bridge::BridgeConfig {
        edge,
        direction,
        url,
        sdp: opt.sdp.clone(),
        latency_ms: opt.latency_ms.unwrap_or(120),
        pixel_format: match opt.pix_format.as_deref() {
            None | Some("yuv422p") => prism_sdk::PixelFormat::Yuv422p,
            Some("nv12") => prism_sdk::PixelFormat::Nv12,
            Some("p210") => prism_sdk::PixelFormat::P210Le,
            Some("p010") => prism_sdk::PixelFormat::P010Le,
            Some(other) => return Err(format!("unsupported --pix-format '{other}'")),
        },
        ffmpeg: opt.ffmpeg.clone().unwrap_or_else(|| "ffmpeg".to_owned()),
        bind: opt
            .bind
            .unwrap_or_else(|| SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0)),
        peer,
        peer_public_key,
        identity,
        frames: opt.frames,
    };
    let n = bridge::run_interruptible(cfg)?;
    println!("bridge {direction:?} {edge:?} finished: {n} access units");
    Ok(ExitCode::SUCCESS)
}

/// A bounded receive succeeds only when every requested frame arrived;
/// an open-ended receive always succeeds once the peer stops.
fn recv_exit(got: u64, requested: Option<usize>) -> ExitCode {
    match requested {
        Some(limit) if got < limit as u64 => ExitCode::FAILURE,
        _ => ExitCode::SUCCESS,
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let res = match args.first().map(String::as_str) {
        Some("identity") => cmd_identity(&args[1..]),
        Some("pair") => parse_opts(&args[1..]).and_then(|o| cmd_pair(&o)),
        Some("pack") => parse_opts(&args[1..]).and_then(|o| cmd_pack(&o)),
        Some("info") => match args.get(1) {
            Some(p) => cmd_info(p),
            None => Err("info requires FILE.pxv".to_owned()),
        },
        Some("play") => match args.get(1) {
            Some(p) => cmd_play(p),
            None => Err("play requires FILE.pxv".to_owned()),
        },
        Some("selftest" | "loopback") => parse_opts(&args[1..]).and_then(|o| cmd_selftest(&o)),
        Some("send") => parse_opts(&args[1..]).and_then(|o| cmd_send(&o)),
        Some("recv") => parse_opts(&args[1..]).and_then(|o| cmd_recv(&o)),
        Some("discover") => cmd_discover(&args[1..]),
        Some("doctor") => cmd_doctor(&args[1..]),
        Some("bridge") => cmd_bridge(&args[1..]),
        Some("studio") => parse_opts(&args[1..]).and_then(|o| {
            let codec = match o.codec {
                CodecChoice::Auto | CodecChoice::T4 => CodecKind::T4,
                CodecChoice::L3 => CodecKind::L3,
                CodecChoice::L2 => CodecKind::L2,
                CodecChoice::Raw => CodecKind::Raw,
                _ => {
                    return Err(
                        "studio currently supports software codecs: auto, t4, l3, l2, raw"
                            .to_owned(),
                    );
                }
            };
            run_studio(&StudioOpts {
                cameras: o.cameras,
                codec,
                fec: FecMode::BurstXor {
                    group_size: BurstGroupSize::G8,
                    interleaved: true,
                },
                fps: o.fps,
                fps_explicit: o.fps_explicit,
                frames: o.frames.unwrap_or(60),
                switch_every: o.switch_every,
                program_out: o.program,
                multiview_out: o.multiview,
                record_dir: o.record_dir,
                json: o.json,
            })
        }),
        _ => {
            usage();
            return ExitCode::FAILURE;
        }
    };
    match res {
        Ok(c) => c,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    fn doctor_mock(script: &str) -> Vec<crate::ffmpeg::Check> {
        use std::os::unix::fs::PermissionsExt;
        let test = std::thread::current();
        let dir = std::env::temp_dir().join(format!(
            "prism-doctor-{}-{}-{}",
            std::process::id(),
            test.name().unwrap(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&dir).unwrap();
        let ffmpeg = dir.join("ffmpeg");
        std::fs::write(&ffmpeg, format!("#!/bin/sh\n{script}\n")).unwrap();
        std::fs::set_permissions(&ffmpeg, std::fs::Permissions::from_mode(0o700)).unwrap();
        let checks = crate::ffmpeg::bridge_checks(ffmpeg.to_str().unwrap()).unwrap();
        std::fs::remove_dir_all(dir).unwrap();
        checks
    }

    #[cfg(unix)]
    #[test]
    fn doctor_rejects_ffmpeg_that_exits_with_failure() {
        let checks = doctor_mock("printf ' rtp\\n srt\\n'\nexit 1");
        assert!(checks.iter().all(|(_, ok, _)| !ok));
    }

    #[cfg(unix)]
    #[test]
    fn doctor_checks_media_capabilities_before_reporting_bridge_readiness() {
        let checks = doctor_mock(
            "case \"$2\" in\n\
             -protocols) printf 'Input:\\n  pipe\\n  srt\\nOutput:\\n  pipe\\n  udp\\n  rtp\\n  srt\\n';;\n\
             -formats) printf ' D  mpegts\\n DE data\\n E rtp\\n';;\n\
             -bsfs) printf 'h264_mp4toannexb\\n';;\n\
             esac",
        );
        let verdicts = checks
            .iter()
            .map(|(name, ok, _)| (*name, *ok))
            .collect::<Vec<_>>();
        assert_eq!(
            verdicts,
            [
                ("ffmpeg", true),
                ("H.264", false),
                ("MPEG-TS", false),
                ("RTP", false),
                ("SRT", false)
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn doctor_bounds_a_hung_ffmpeg() {
        let start = Instant::now();
        let checks = doctor_mock("printf 'Input:\\n  srt\\n'\nexec /bin/sleep 30");
        assert!(start.elapsed() < Duration::from_secs(5));
        assert!(!checks[0].1 && checks[0].2.contains("timed out"));
        assert!(checks.iter().all(|(_, ok, _)| !ok));
    }

    #[test]
    fn latency_summary_reports_p99_without_using_the_maximum() {
        let samples: Vec<_> = (1..=200).rev().map(|ms| ms * 1_000_000).collect();
        assert_eq!(stats_ms(&samples), (101.0, 191.0, 199.0));
    }

    #[test]
    fn receiver_uses_default_bind_unless_explicitly_supplied() {
        let mut opt = Opts::default();
        assert_eq!(
            "0.0.0.0:5290".parse::<SocketAddr>().unwrap(),
            recv_bind(&opt)
        );
        opt.bind = Some("127.0.0.1:0".parse().unwrap());
        assert_eq!(opt.bind.unwrap(), recv_bind(&opt));
    }

    #[test]
    fn discovered_destination_uses_paired_fingerprint_and_rejects_ambiguous_names() {
        let peer = pairing::Peer {
            name: "saved-camera".to_owned(),
            public_key: [7; 32],
        };
        let advert = discovery::Advertisement {
            name: "studio".to_owned(),
            addr: "192.0.2.10:5290".parse().unwrap(),
            fingerprint: Some(peer.fingerprint()),
        };
        let (addr, public_hex) = select_discovered_destination(
            "studio",
            std::slice::from_ref(&advert),
            std::slice::from_ref(&peer),
        )
        .unwrap();
        assert_eq!(advert.addr, addr);
        assert_eq!(peer.public_hex(), public_hex);
        assert!(
            select_discovered_destination("studio", std::slice::from_ref(&advert), &[]).is_err()
        );
        let mut second = advert.clone();
        second.addr = "192.0.2.11:5290".parse().unwrap();
        assert!(select_discovered_destination("studio", &[advert, second], &[peer]).is_err());
    }

    #[test]
    fn recv_reports_failure_when_fewer_frames_arrive_than_requested() {
        assert_eq!(ExitCode::FAILURE, recv_exit(3, Some(5)));
        assert_eq!(ExitCode::SUCCESS, recv_exit(5, Some(5)));
        assert_eq!(ExitCode::SUCCESS, recv_exit(5, None));
    }
}
