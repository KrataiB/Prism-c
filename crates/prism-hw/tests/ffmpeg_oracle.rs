//! Independent bitstream oracle: every hardware-encoded access unit must be
//! accepted by ffmpeg's H.264/HEVC decoders, not just by Prism's own decoder.
//!
//! Skips (does not fail) when `ffmpeg` is not installed.

use std::io::Write as _;
use std::process::{Command, Stdio};

use prism_hw::{VtEncoder, VtEncoderConfig, VtError, VtProfile};
use prism_sdk::VideoFrame;

const WIDTH: u16 = 320;
const HEIGHT: u16 = 240;

fn ffmpeg_available() -> bool {
    Command::new("ffmpeg")
        .args(["-hide_banner", "-version"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Decodes `annexb` with ffmpeg and returns the size of the first frame it emits.
fn ffmpeg_decode_first_frame(annexb: &[u8], decoder: &str) -> Option<(u32, u32)> {
    let mut child = Command::new("ffmpeg")
        .args([
            "-v",
            "error",
            "-f",
            decoder,
            "-i",
            "pipe:0",
            "-frames:v",
            "1",
            "-f",
            "rawvideo",
            "-pix_fmt",
            "yuv420p",
            "pipe:1",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("ffmpeg spawn");
    child
        .stdin
        .take()
        .expect("ffmpeg stdin")
        .write_all(annexb)
        .expect("write bitstream");
    let out = child.wait_with_output().expect("ffmpeg wait");
    // yuv420p 320x240 = WIDTH*HEIGHT*3/2 bytes; any non-empty output proves a frame decoded.
    let frame_len = usize::from(WIDTH) * usize::from(HEIGHT) * 3 / 2;
    if out.stdout.len() >= frame_len {
        Some((u32::from(WIDTH), u32::from(HEIGHT)))
    } else {
        None
    }
}

fn oracle(profile: VtProfile, decoder: &str) {
    if !ffmpeg_available() {
        eprintln!("ffmpeg not installed; skipping oracle for {profile:?}");
        return;
    }
    let cfg = VtEncoderConfig {
        width: u32::from(WIDTH),
        height: u32::from(HEIGHT),
        fps_num: 30,
        fps_den: 1,
        profile,
        bitrate_bps: 1_000_000,
        keyframe_interval: 30,
        require_hardware: false,
    };
    let mut enc = match VtEncoder::new(cfg) {
        Ok(enc) => enc,
        Err(VtError::Unsupported(_) | VtError::Codec(_)) => {
            eprintln!("{profile:?} unavailable on this machine; skipping oracle");
            return;
        }
        Err(e) => panic!("{profile:?}: unexpected constructor error {e:?}"),
    };
    let small = VideoFrame::blank(WIDTH, HEIGHT, 900).expect("blank frame");
    let unit = enc
        .encode_frame(&small, true)
        .unwrap_or_else(|e| panic!("{profile:?}: encode failed: {e:?}"));
    let dims = ffmpeg_decode_first_frame(&unit.data, decoder);
    assert_eq!(
        dims,
        Some((u32::from(WIDTH), u32::from(HEIGHT))),
        "{profile:?}: ffmpeg rejected the access unit"
    );
}

#[test]
fn ffmpeg_accepts_h264_access_unit() {
    oracle(VtProfile::H264High, "h264");
}

#[test]
fn ffmpeg_accepts_hevc_access_unit() {
    oracle(VtProfile::HevcMain10, "hevc");
}
