//! Hosted microbenchmark of optional driver properties. No network, no scale.

use super::VtEncoder;
use crate::{LiveEncoderConfig, annexb};
use apple_cf::cf::CFNumber;
use prism_platform::clock::{request_video_qos, wait_until};
use prism_sdk::{FrameBuffer, VideoFrame};
use std::time::{Duration, Instant};
use videotoolbox::ffi;

#[derive(Debug, Clone, Copy)]
enum Hint {
    Standard,
    MaximumRate,
    OneReference,
    Speed,
    Cavlc,
    Cabac,
}

impl Hint {
    #[allow(unsafe_code)]
    fn apply(self, encoder: &VtEncoder) -> bool {
        let rate = CFNumber::from_i64(i64::from(encoder.cfg.fps_num));
        let one = CFNumber::from_i64(1);
        // SAFETY: Only this ignored macOS 15+ study uses these system keys.
        // The number objects live across the call, and both entropy values
        // and the Boolean are system constants of the documented CF type.
        unsafe {
            let (key, value): (ffi::CFStringRef, ffi::CFTypeRef) = match self {
                Self::Standard => return true,
                Self::MaximumRate => (
                    ffi::kVTCompressionPropertyKey_MaximumRealTimeFrameRate,
                    rate.as_ptr().cast(),
                ),
                Self::OneReference => (
                    ffi::kVTCompressionPropertyKey_ReferenceBufferCount,
                    one.as_ptr().cast(),
                ),
                Self::Speed => (
                    ffi::kVTCompressionPropertyKey_MaximizePowerEfficiency,
                    ffi::kCFBooleanFalse.cast(),
                ),
                Self::Cavlc => (
                    ffi::kVTCompressionPropertyKey_H264EntropyMode,
                    ffi::kVTH264EntropyMode_CAVLC.cast(),
                ),
                Self::Cabac => (
                    ffi::kVTCompressionPropertyKey_H264EntropyMode,
                    ffi::kVTH264EntropyMode_CABAC.cast(),
                ),
            };
            encoder.session.set_property(key, value).is_ok()
        }
    }
}

fn quantiles(samples: &mut [u128]) -> [u128; 3] {
    samples.sort_unstable();
    [50, 95, 99].map(|p| samples[(samples.len() * p).div_ceil(100) - 1])
}

#[test]
#[ignore = "requires a macOS 15+ runner with VideoToolbox"]
fn compare_live_hints() {
    let mode = match std::env::var("MODE").unwrap().as_str() {
        "avc" => LiveEncoderConfig::Avc,
        "hevc" => LiveEncoderConfig::Hevc,
        _ => panic!("select avc or hevc"),
    };
    let cfg = mode.encoder();
    let hevc = cfg.profile.is_hevc();
    let detail = std::env::var("PRISM_SCENE").unwrap() == "detail";
    let mut surfaces = Vec::new();
    for phase in 0..2 {
        let input = if detail {
            VideoFrame::synthetic_detail_1080p(phase)
        } else {
            VideoFrame::synthetic_1080p(phase)
        };
        let mut image = FrameBuffer::blank(mode.format(), 0).unwrap();
        let (y, uv) = image.planes_mut();
        for (dst, sample) in y.iter_mut().zip(input.y) {
            *dst = sample.clamp(16, 235);
        }
        uv.fill(128);
        surfaces.push(mode.prepare_surface(&image).unwrap());
    }
    let mut settings = vec![
        Hint::Standard,
        Hint::MaximumRate,
        Hint::OneReference,
        Hint::Speed,
    ];
    if !hevc {
        settings.extend([Hint::Cavlc, Hint::Cabac]);
    }
    request_video_qos().unwrap();
    for hint in settings.iter().chain(settings.iter().rev()) {
        let mut encoder = VtEncoder::new_live(cfg).unwrap();
        if !hint.apply(&encoder) {
            println!("vt-study {mode:?} {hint:?} rejected");
            continue;
        }
        let mut decoder = mode.decoder().unwrap();
        let mut encode = Vec::with_capacity(180);
        let mut decode = Vec::with_capacity(180);
        let mut both = Vec::with_capacity(180);
        let mut bytes = 0;
        let start = Instant::now();
        for id in 0..220_u32 {
            let pts = id * 1500;
            let force = id.is_multiple_of(20);
            wait_until(start + Duration::from_nanos(u64::from(id) * 1_000_000_000 / 60));
            let at = Instant::now();
            let unit = encoder
                .encode_live_surface(&surfaces[id as usize % 2], pts, force)
                .unwrap();
            let idr = annexb::inspect_live(&unit.data, hevc).unwrap();
            assert!(!force || idr);
            assert_eq!(unit.pts_90khz, pts);
            let middle = Instant::now();
            let pixels = decoder
                .decode_pixel_buffer(&unit.data, pts)
                .unwrap()
                .unwrap();
            let end = Instant::now();
            assert_eq!((pixels.width(), pixels.height()), (1920, 1080));
            assert_eq!(pixels.pixel_format(), super::FOURCC_420V);
            if id >= 40 {
                encode.push((middle - at).as_micros());
                decode.push((end - middle).as_micros());
                both.push((end - at).as_micros());
                bytes += unit.data.len();
            }
        }
        println!(
            "vt-study {mode:?} {hint:?} {bytes} {:?} {:?} {:?}",
            quantiles(&mut encode),
            quantiles(&mut decode),
            quantiles(&mut both)
        );
    }
}
