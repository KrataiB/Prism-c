//! Opt-in fidelity gate. Keep comparison work outside the timing harness.
#![cfg(feature = "jpegxs")]

use prism_sdk::{
    CodecKind, FramePolicy, JpegXsConfig, KeyIdentity, Publisher, StreamConfig, Subscription,
    VideoFrame,
};
use std::net::{Ipv4Addr, SocketAddr};
use std::time::Duration;

fn scene(id: u32) -> VideoFrame {
    let mut picture = VideoFrame::synthetic_1080p(id);
    let mut state = 37_u32;
    for (i, y) in picture.y.iter_mut().enumerate() {
        let (x, row) = (i % 1920, i / 1920);
        let offset = x + id as usize * 11;
        if (340..660).contains(&row) {
            // Moving diagonal fine detail with deterministic sensor noise.
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            *y = 16 + ((offset + row * 2) % 210) as u8 + (state >> 29) as u8;
        } else if row > 800 && (offset % 41 < 3 || row % 37 < 3) {
            *y = 235;
        }
    }
    picture
}

// Nonoverlapping 8x8 blocks, population covariance, 8-bit dynamic range.
fn ssim(a: &[u8], b: &[u8]) -> f64 {
    assert_eq!(a.len(), 1920 * 1080);
    assert_eq!(a.len(), b.len());
    let mut sum = 0.0;
    let mut bands = [(0.0, 0.0, 0.0); 9];
    for row in (0..1080).step_by(8) {
        let band = [16, 144, 288, 416, 544, 688, 816, 944, 1080].partition_point(|&end| end <= row);
        for col in (0..1920).step_by(8) {
            let mut moments = [0.0; 5];
            for j in row..row + 8 {
                for i in j * 1920 + col..j * 1920 + col + 8 {
                    let (x, y) = (f64::from(a[i]), f64::from(b[i]));
                    for (m, value) in moments.iter_mut().zip([x, y, x * x, y * y, x * y]) {
                        *m += value / 64.0;
                    }
                }
            }
            let [x, y, xx, yy, xy] = moments;
            let c1 = 2.55_f64.powi(2);
            let c2 = 7.65_f64.powi(2);
            let score = (2.0 * x * y + c1) * (2.0 * (xy - x * y) + c2)
                / ((x * x + y * y + c1) * (xx - x * x + yy - y * y + c2));
            sum += score;
            bands[band].0 += score;
            bands[band].1 += xx + yy - 2.0 * xy;
            bands[band].2 += 1.0;
        }
    }
    let detail = bands.map(|(score, mse, blocks)| (score / blocks, mse / blocks));
    eprintln!("strip SSIM-Y and MSE-Y {detail:.5?}");
    sum / (240.0 * 135.0)
}

#[test]
fn fidelity_metrics_match_constant_images() {
    let a = vec![0; 1920 * 1080];
    let b = vec![255; a.len()];
    let black = VideoFrame::blank(1920, 1080, 0).unwrap();
    let mut white = black.clone();
    white.y.fill(255);
    assert!(black.quality_against(&white).0.abs() < 1e-9);
    assert!(black.quality_against(&black).0.is_infinite());
    assert!((ssim(&a, &a) - 1.0).abs() < 1e-9);
    assert!((ssim(&a, &b) - 1.0 / 10_001.0).abs() < 1e-9);
}

#[test]
#[ignore = "Studio qualification uses the release build on Apple Silicon"]
fn studio_quality() {
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, 0));
    let tx = KeyIdentity::generate().unwrap();
    let rx = KeyIdentity::generate().unwrap();
    let kind = CodecKind::JpegXs(JpegXsConfig::default());
    let mut cfg = StreamConfig::default_1080p60(addr, rx, tx.public_key(), kind);
    let bound = Publisher::bind(
        StreamConfig::default_1080p60(addr, tx, cfg.local_identity.public_key(), kind),
        false,
    )
    .unwrap();
    cfg.peer_addr = Some(SocketAddr::from((
        Ipv4Addr::LOCALHOST,
        bound.local_port().unwrap(),
    )));
    let (ack, wait) = std::sync::mpsc::channel();
    let task = std::thread::spawn(move || {
        let mut subscription = Subscription::connect(cfg, false).unwrap();
        let receiver = subscription.receiver();
        receiver.set_frame_policy(FramePolicy::DropIncomplete, Duration::from_secs(2));
        let mut passed = true;
        for id in 0..8 {
            let picture = receiver.recv_frame(20_000).unwrap().unwrap();
            assert!(picture.is_complete());
            assert_eq!(picture.frame_id, id);
            let reference = scene(id % 4);
            let output = picture.frame;
            let (y, u, v, _) = output.quality_against(&reference);
            let scores = [y, u, v];
            let similarity = ssim(&reference.y, &output.y);
            eprintln!("frame {id} PSNR YUV {scores:?} luma SSIM {similarity}");
            passed &= scores.iter().all(|v| *v >= 40.0) && similarity >= 0.98;
            ack.send(()).unwrap();
        }
        passed
    });
    let mut sender = Publisher::new();
    sender.attach(bound.accept().unwrap()).unwrap();
    for size in [225_000, 250_000] {
        for id in 0..4 {
            let mut picture = scene(id);
            picture.pts_90khz = if size == 225_000 {
                id * 1500
            } else {
                (id + 4) * 1500
            };
            assert_eq!(sender.send_studio(&picture, size).unwrap(), 1);
            wait.recv_timeout(Duration::from_secs(20)).unwrap();
        }
    }
    assert!(task.join().unwrap(), "Studio fidelity below target");
}
