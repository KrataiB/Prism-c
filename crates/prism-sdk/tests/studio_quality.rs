//! Opt-in fidelity gate. Keep comparison work outside the timing harness.
#![cfg(feature = "jpegxs")]

use prism_sdk::{
    CodecKind, FramePolicy, JpegXsConfig, KeyIdentity, Publisher, StreamConfig, Subscription,
    VideoFrame,
};
use std::net::{Ipv4Addr, SocketAddr};
use std::time::Duration;

#[path = "support/studio_scene.rs"]
mod studio_scene;
use studio_scene::{scene, ssim};

#[test]
fn fidelity_metrics_match_constant_images() {
    let a = vec![0; 1920 * 1080];
    let b = vec![255; a.len()];
    let strip = &a[..1920 * 16];
    assert!((studio_scene::strip_metrics(strip, strip).0 - 1.0).abs() < 1e-9);
    assert!((studio_scene::strip_metrics(strip, &b[..strip.len()]).1 - 65_025.0).abs() < 1e-9);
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
    measure(prism_sdk::StudioProfile::Main);
}

#[test]
#[ignore = "Studio High qualification uses the release build on Apple Silicon"]
fn studio_high_quality() {
    measure(prism_sdk::StudioProfile::High);
}

fn measure(profile: prism_sdk::StudioProfile) {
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
            assert_eq!(
                sender
                    .send_studio_with_profile(&picture, size, profile)
                    .unwrap(),
                1
            );
            wait.recv_timeout(Duration::from_secs(20)).unwrap();
        }
    }
    assert!(task.join().unwrap(), "Studio fidelity below target");
}
