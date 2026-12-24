use prism_hw::{HwProfile, LiveEncoderConfig, annexb};
use prism_sdk::PixelFormat;
#[test]
fn live_presets_match_transport() {
    for (preset, rate, profile) in [
        (LiveEncoderConfig::Avc, 48_000_000, HwProfile::H264High),
        (LiveEncoderConfig::Hevc, 38_000_000, HwProfile::HevcMain),
        (LiveEncoderConfig::Preview, 2_000_000, HwProfile::H264High),
    ] {
        let cfg = preset.encoder();
        assert_eq!(cfg.profile, profile);
        assert_eq!(cfg.bitrate_bps, rate);
        assert_eq!(cfg.keyframe_interval, 20);
        assert_eq!(cfg.profile.prism_pixel_format(), PixelFormat::Nv12);
        assert!(cfg.require_hardware);
    }
}
#[test]
fn live_parser_rejects_partial_units_and_distinguishes_cra() {
    let sets = vec![vec![0x67, 1], vec![0x68, 1]];
    let unit = annexb::try_to_annexb(&sets, &[0, 2, 0x65, 0xb8], 2).unwrap();
    assert!(annexb::inspect_live(&unit, false).unwrap());
    assert!(annexb::try_to_annexb(&sets, &[0, 2, 0x65, 1, 0, 3, 1], 2).is_err());
    assert!(annexb::inspect_live(&[0, 0, 1, 0x65, 1], false).is_err());
    assert!(annexb::inspect_live(&[0, 0, 1, 0x2a, 1, 0x80], true).is_err());
    assert!(!annexb::inspect_live(&[0, 0, 1, 0x41, 0xc0], false).unwrap());
    assert!(annexb::inspect_live(&[0, 0, 1, 0x41, 0xa0], false).is_err());
}

#[test]
fn preview_preserves_chroma_order_and_pts() {
    use prism_sdk::FrameBuffer;
    let mut bytes = vec![32; 1920 * 1080];
    bytes.extend([67, 201].into_iter().cycle().take(1920 * 540));
    let input = FrameBuffer::new(LiveEncoderConfig::Avc.format(), u32::MAX, bytes).unwrap();
    let mut preview = FrameBuffer::blank(LiveEncoderConfig::Preview.format(), 0).unwrap();
    prism_hw::preview_nv12(&input, &mut preview).unwrap();
    assert_eq!(preview.pts_90khz(), u32::MAX);
    let (y, uv) = preview.planes();
    assert_eq!(y, &vec![32; 640 * 360]);
    assert!(uv.as_chunks::<2>().0.iter().all(|pair| *pair == [67, 201]));
}

#[test]
fn require_parameters_before_the_first_slice() {
    for data in [
        &[0, 0, 1, 0x65, 0xb8, 0, 0, 1, 0x67, 1, 0, 0, 1, 0x68, 1][..],
        &[0, 0, 1, 0x41, 0xc0, 0, 0, 1],
        &[0, 0, 1, 0xc1, 0xc0],
        &[0, 0, 1, 0x41, 0xc0, 0, 0, 1, 0x41, 0xc0],
    ] {
        assert!(annexb::inspect_live(data, false).is_err());
    }
}
