//! Hardware-dependent UHD tests. Run explicitly on the device being qualified.
#![cfg(target_os = "macos")]

use std::net::{Ipv4Addr, SocketAddr};
use std::thread;
use std::time::Duration;

use prism_hw::{HwDecoder, HwEncoderConfig, HwProfile};
use prism_sdk::{
    CodecKind, ColorMatrix, ColorRange, FrameBuffer, GeometryId, KeyIdentity, PixelFormat,
    Receiver, Sender, StreamConfig, VideoFormat,
};

fn video_uhd_round_trip(width: u16, height: u16) {
    use prism_hw::HwEncoder;

    let profile = HwProfile::HevcMain42210;
    let format = VideoFormat {
        width,
        height,
        fps_num: 60,
        fps_den: 1,
        pixel_format: PixelFormat::P210Le,
        color_matrix: ColorMatrix::Bt709,
        color_range: ColorRange::Limited,
    };
    let config = HwEncoderConfig {
        width: u32::from(width),
        height: u32::from(height),
        ..HwEncoderConfig::hevc_422_1080p(60, 40_000_000)
    };
    let samples = usize::from(width) * usize::from(height) * 2;
    // Constant luma with ten-bit code 513 and neutral chroma. The low two
    // sample bits distinguish the native path from an 8-bit conversion.
    let mut pixels = vec![0_u8; samples * 2];
    for (i, sample) in pixels.as_chunks_mut::<2>().0.iter_mut().enumerate() {
        let value = if i < samples / 2 { 513_u16 } else { 512_u16 };
        sample.copy_from_slice(&(value << 6).to_le_bytes());
    }
    let input = FrameBuffer::new(format, 1500, pixels).unwrap();
    assert_eq!(
        format,
        prism_hw::probe_stream(config, &input).unwrap().format
    );
    let mut encoder = HwEncoder::new(config).unwrap();
    encoder.set_bitrate_bps(35_000_000).unwrap();
    let access_unit = encoder.encode_buffer(&input, true).unwrap();
    assert!(access_unit.is_idr);
    let tx_id = KeyIdentity::generate().unwrap();
    let rx_id = KeyIdentity::generate().unwrap();
    let (tx_pub, rx_pub) = (tx_id.public_key(), rx_id.public_key());
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, 0));
    let codec = CodecKind::External {
        profile: profile.prism_profile(),
        geometry_id: GeometryId::EvenRowBoundaries,
        pixel_format: format.pixel_format,
        max_unit_bytes: 2_835_600,
    };
    let mut rx_cfg = StreamConfig::default_1080p60(addr, rx_id, tx_pub, codec);
    rx_cfg.width = width;
    rx_cfg.height = height;
    let bound = Receiver::bind(rx_cfg).unwrap();
    let mut tx_cfg = StreamConfig::default_1080p60(addr, tx_id, rx_pub, codec);
    tx_cfg.width = width;
    tx_cfg.height = height;
    tx_cfg.peer_addr = Some(SocketAddr::from((
        Ipv4Addr::LOCALHOST,
        bound.local_port().unwrap(),
    )));
    let expected = access_unit.data.clone();
    let rx = thread::spawn(move || {
        let mut rx = bound.accept().unwrap();
        rx.set_frame_policy(
            prism_sdk::FramePolicy::DropIncomplete,
            Duration::from_secs(2),
        );
        let unit = rx.recv_access_unit(2000).unwrap().unwrap();
        assert_eq!(expected, unit.payload);
        let decoded = HwDecoder::new(profile)
            .decode_pixel_buffer(&unit.payload, unit.pts_90khz)
            .unwrap()
            .unwrap();
        rx.finish_access_unit(unit, true).unwrap();
        assert_eq!(
            (usize::from(width), usize::from(height)),
            (decoded.width(), decoded.height())
        );
        assert_eq!(u32::from_be_bytes(*b"x422"), decoded.pixel_format());
    });
    let mut tx = Sender::connect(tx_cfg).unwrap();
    assert_eq!(2_835_600, tx.max_access_unit_bytes());
    assert!(tx.send_access_unit(&vec![0; 2_835_601], 0, true).is_err());
    let report = tx
        .send_access_unit(&access_unit.data, access_unit.pts_90khz, true)
        .unwrap();
    assert_eq!(0, report.frame_id);
    rx.join().unwrap();
}

#[test]
#[ignore = "requires a VideoToolbox 4K HEVC 4:2:2 encoder and decoder"]
fn videotoolbox_4k_prism_loopback() {
    video_uhd_round_trip(3840, 2160);
}

#[test]
#[ignore = "requires a VideoToolbox 8K HEVC 4:2:2 encoder and decoder"]
fn videotoolbox_8k_prism_loopback() {
    video_uhd_round_trip(7680, 4320);
}

#[test]
#[ignore = "runs a hardware soak test for PRISM_SOAK_SECONDS (180 by default)"]
fn videotoolbox_sustained_prism_loopback() {
    sustained(1920, 1080, 25);
}

#[test]
#[ignore = "requires sustained hardware HEVC 4:2:2 at 4K60"]
fn videotoolbox_sustained_4k60() {
    sustained(3840, 2160, 50);
}

fn sustained(width: u16, height: u16, mbps: u32) {
    use std::sync::mpsc;
    use std::time::Instant;

    use prism_hw::HwEncoder;
    use prism_sdk::{FramePolicy, RateControlConfig, SdkError, VideoFrame};

    let seconds: u32 = std::env::var("PRISM_SOAK_SECONDS").map_or(180, |value| {
        value.parse().expect("invalid PRISM_SOAK_SECONDS")
    });
    assert!((1..=86_400).contains(&seconds));
    let frame_count = seconds * 60;
    let profile = HwProfile::HevcMain42210;
    let config = HwEncoderConfig {
        width: u32::from(width),
        height: u32::from(height),
        ..HwEncoderConfig::efficient_1080p60(mbps).unwrap()
    };
    let mut frames = [0, 1].map(|id| {
        if width == 1920 {
            return VideoFrame::synthetic_1080p(id);
        }
        let mut frame = VideoFrame::blank(width, height, id * 1500).unwrap();
        for (i, y) in frame.y.iter_mut().enumerate() {
            *y = 16 + (((i % usize::from(width) + id as usize * 32) / 480) % 8) as u8 * 28;
        }
        frame.u.fill(100);
        frame.v.fill(128);
        frame
    });
    // Prepare retained 4K sources before the handshake. The timed UHD
    // path takes the same borrowed IOSurfaces as a capture application.
    let surfaces = if width == 3840 {
        let mut seed = HwEncoder::new(config).unwrap();
        let mut decoder = HwDecoder::new(profile);
        Some(frames.each_ref().map(|frame| {
            let unit = seed.encode_frame(frame, true).unwrap();
            let pixels = decoder
                .decode_pixel_buffer(&unit.data, unit.pts_90khz)
                .unwrap()
                .unwrap();
            let surface = pixels.io_surface().expect("native IOSurface required");
            (pixels, surface)
        }))
    } else {
        None
    };
    let mut encoder = HwEncoder::new(config).unwrap();
    let tx_id = KeyIdentity::generate().unwrap();
    let rx_id = KeyIdentity::generate().unwrap();
    let (tx_pub, rx_pub) = (tx_id.public_key(), rx_id.public_key());
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, 0));
    let codec = CodecKind::External {
        profile: profile.prism_profile(),
        geometry_id: GeometryId::EvenRowBoundaries,
        pixel_format: profile.prism_pixel_format(),
        max_unit_bytes: 2_835_600,
    };
    let mut rx_cfg = StreamConfig::default_1080p60(addr, rx_id, tx_pub, codec);
    rx_cfg.width = width;
    rx_cfg.height = height;
    let bound = Receiver::bind(rx_cfg).unwrap();
    let mut tx_cfg = StreamConfig::default_1080p60(addr, tx_id, rx_pub, codec);
    tx_cfg.width = width;
    tx_cfg.height = height;
    tx_cfg.peer_addr = Some(SocketAddr::from((
        Ipv4Addr::LOCALHOST,
        bound.local_port().unwrap(),
    )));
    let (start_tx, start_rx) = mpsc::channel::<Instant>();
    let rx = thread::spawn(move || {
        let mut rx = bound.accept().unwrap();
        rx.set_frame_policy(FramePolicy::DropIncomplete, Duration::from_millis(50));
        let mut decoder = HwDecoder::new(profile);
        let mut histogram = [0_u64; 1001];
        let mut completed = 0_u64;
        let mut start = None;
        loop {
            match rx.recv_access_unit(2000) {
                Ok(Some(unit)) => {
                    let origin = *start.get_or_insert_with(|| start_rx.recv().unwrap());
                    let native = decoder.decode_pixel_buffer(&unit.payload, unit.pts_90khz);
                    let ok = matches!(native,Ok(Some(ref image)) if image.width()==usize::from(width)
                            && image.height()==usize::from(height) && image.pixel_format()==u32::from_be_bytes(*b"x422"));
                    assert_eq!(unit.pts_90khz, unit.frame_id.wrapping_mul(1500));
                    let frame_id = unit.frame_id;
                    rx.finish_access_unit(unit, ok).unwrap();
                    if ok {
                        completed += 1;
                        let scheduled =
                            origin + Duration::from_nanos(u64::from(frame_id) * 1_000_000_000 / 60);
                        let interval = Instant::now().saturating_duration_since(scheduled);
                        let bucket = (interval.as_micros() / 100).min(1000) as usize;
                        histogram[bucket] += 1;
                    }
                }
                Ok(None) | Err(SdkError::Closed) => break,
                Err(error) => panic!("soak receive failed: {error}"),
            }
        }
        let mut cumulative = 0;
        let p95_bucket = histogram
            .iter()
            .position(|count| {
                cumulative += count;
                cumulative >= (completed * 95).div_ceil(100)
            })
            .unwrap_or(1000);
        (completed, p95_bucket)
    });

    let mut tx = Sender::connect(tx_cfg).unwrap();
    tx.enable_rate_control(RateControlConfig {
        min_mbps: 6,
        target_mbps: mbps,
        max_mbps: mbps,
        latency_budget: Duration::from_nanos(1_000_000_000 / 60),
    })
    .unwrap();
    let start = Instant::now();
    start_tx.send(start).unwrap();
    for id in 0..frame_count {
        let deadline = start + Duration::from_nanos(u64::from(id) * 1_000_000_000 / 60);
        if let Some(wait) = deadline.checked_duration_since(Instant::now()) {
            thread::sleep(wait);
        }
        let force = tx.prepare_access_unit().unwrap();
        let rate = tx.rate_recommendation().unwrap();
        encoder
            .set_bitrate_bps(rate.bitrate_mbps * 1_000_000)
            .unwrap();
        let index = id as usize % 2;
        let pts = id.wrapping_mul(1500);
        let unit = if let Some(inputs) = &surfaces {
            encoder
                .encode_surface(&inputs[index].1, pts, force || id == 0)
                .unwrap()
        } else {
            let frame = &mut frames[index];
            frame.pts_90khz = pts;
            encoder.encode_frame(frame, force || id == 0).unwrap()
        };
        tx.send_access_unit(&unit.data, unit.pts_90khz, unit.is_idr)
            .unwrap();
    }
    let elapsed = start.elapsed();
    let misses = tx.network_stats().deadline_misses;
    // Allow the receiver to drain the last picture before CONTROL Close.
    thread::sleep(Duration::from_millis(50));
    tx.close();
    let (decoded, p95) = rx.join().unwrap();
    eprintln!(
        "{decoded}/{frame_count} decoded in {elapsed:?}, scheduled latency p95 bucket {p95} (0.1 ms), {misses} send deadline misses"
    );
    assert_eq!(u64::from(frame_count), decoded);
    assert!(elapsed <= Duration::from_secs(u64::from(seconds)).mul_f64(1.001));
    assert!(p95 < 120, "scheduled p95 must be below 12 ms");
    assert!(misses * 1000 < decoded);
}
