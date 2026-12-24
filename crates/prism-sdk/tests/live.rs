//! Synthetic access units test transport and recovery independently of hardware.
use prism_sdk::{
    AudioCodec, CodecKind, CodecProfile, GeometryId, KeyIdentity, PixelFormat, Publisher,
    StreamConfig, Subscription, Tally,
};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

fn config(a: u8, b: u8) -> StreamConfig {
    StreamConfig::default_1080p60(
        "127.0.0.1:0".parse().unwrap(),
        KeyIdentity::from_secret_bytes([a; 32]),
        KeyIdentity::from_secret_bytes([b; 32]).public_key(),
        CodecKind::External {
            profile: CodecProfile::Avc422,
            geometry_id: GeometryId::EvenRowBoundaries,
            pixel_format: PixelFormat::Nv12,
            max_unit_bytes: 100_000,
        },
    )
}

#[test]
fn unrelated_datagrams_do_not_interrupt_paired_video_or_feedback() {
    let bound = Publisher::bind(config(9, 1), false).unwrap();
    let mut cfg = config(1, 9);
    cfg.peer_addr = Some(([127, 0, 0, 1], bound.local_port().unwrap()).into());
    let join = thread::spawn(move || Subscription::connect(cfg, false).unwrap());
    let mut tx = bound.accept().unwrap();
    let mut sub = join.join().unwrap();
    let other = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    for port in [
        tx.local_port().unwrap(),
        sub.receiver().local_port().unwrap(),
    ] {
        let peer = std::net::SocketAddr::from(([127, 0, 0, 1], port));
        // One byte past the Prism buffer, below the macOS send limit.
        other
            .send_to(&[0; prism::protocol::P2_MAX_PACKET + 1], peer)
            .unwrap();
        other.send_to(&[], peer).unwrap();
    }
    tx.poll_feedback().unwrap();
    tx.send_access_unit(b"unit", 90, true).unwrap();
    let rx = sub.receiver();
    let unit = rx.recv_access_unit(2000).unwrap().unwrap();
    assert_eq!(unit.payload, b"unit");
    rx.finish_access_unit(unit, true).unwrap();
    tx.poll_feedback().unwrap();
}

#[test]
fn late_audio_can_follow_video_without_consuming_the_next_picture() {
    let bound = Publisher::bind(config(9, 1), true).unwrap();
    let mut cfg = config(1, 9);
    cfg.peer_addr = Some(([127, 0, 0, 1], bound.local_port().unwrap()).into());
    let join = thread::spawn(move || Subscription::connect(cfg, true).unwrap());
    let mut tx = bound.accept().unwrap();
    let mut sub = join.join().unwrap();
    let rx = sub.receiver();
    let pts = u32::MAX - 1499;
    tx.send_access_unit(b"first", pts, true).unwrap();
    let first = rx.recv_access_unit(2000).unwrap().unwrap();
    rx.finish_access_unit(first, true).unwrap();
    assert!(rx.recv_timed_audio_for(pts, 0, 0).unwrap().is_none());
    // An early frame beyond the wrap must stay queued while the current
    // frame arrives in three fragments, after the trailing video parity.
    tx.send_audio(AudioCodec::Lpcm16, 0, &[2; 3200]).unwrap();
    tx.send_audio(AudioCodec::Lpcm16, pts, &[1; 3200]).unwrap();
    let (audio, ready) = rx.recv_timed_audio_for(pts, 0, 2000).unwrap().unwrap();
    assert_eq!((audio.pts_90khz, audio.data), (pts, vec![1; 3200]));
    assert!(ready <= Instant::now());

    tx.send_access_unit(b"second", 0, false).unwrap();
    assert!(rx.recv_timed_audio_for(pts, 0, 2000).unwrap().is_none());
    assert!(rx.recv_timed_audio_for(pts, 0, 0).unwrap().is_none());
    let second = rx.recv_access_unit(0).unwrap().unwrap();
    assert_eq!(second.payload, b"second");
    rx.finish_access_unit(second, true).unwrap();
    assert_eq!(rx.pop_audio_for(0, 0).unwrap().data, vec![2; 3200]);
    assert!(rx.recv_access_unit(0).unwrap().is_none());

    tx.send_access_unit(b"third", 1500, false).unwrap();
    assert!(rx.recv_timed_audio_for(0, 0, 2000).unwrap().is_none());
    rx.expire_before(3);
    assert!(rx.recv_access_unit(0).unwrap().is_none());
}

#[test]
fn four_subscribers_share_video_with_independent_tally() {
    let mut publisher = Publisher::new();
    let mut receivers = Vec::new();
    for id in 1..=4 {
        let bound = Publisher::bind(config(9, id), true).unwrap();
        let port = bound.local_port().unwrap();
        let mut cfg = config(id, 9);
        cfg.peer_addr = Some(([127, 0, 0, 1], port).into());
        let join = thread::spawn(move || Subscription::connect(cfg, true).unwrap());
        let sender = bound.accept().unwrap();
        publisher.attach(sender).unwrap();
        let mut sub = join.join().unwrap();
        sub.set_tally(Tally {
            program: id == 1,
            preview: id == 2,
        })
        .unwrap();
        receivers.push(sub);
    }
    let end = Instant::now() + Duration::from_secs(3);
    while publisher.tally()
        != (Tally {
            program: true,
            preview: true,
        })
    {
        assert!(Instant::now() < end);
        thread::sleep(Duration::from_millis(2));
    }
    assert!(publisher.needs_idr());
    assert!(!publisher.wait_for_sent(1, Duration::ZERO).unwrap());
    assert_eq!(publisher.send_metadata(b"camera-A").unwrap(), 4);
    assert_eq!(
        publisher
            .send_audio(AudioCodec::Lpcm16, 900, Arc::from([0u8; 3200]))
            .unwrap(),
        4
    );
    let data: Arc<[u8]> = Arc::from([0x42u8; 3000]);
    assert_eq!(
        publisher
            .send_access_unit(Arc::clone(&data), 900, true)
            .unwrap(),
        4
    );
    assert!(publisher.wait_for_sent(1, Duration::from_secs(2)).unwrap());
    assert!(publisher.wait_for_sent(1, Duration::ZERO).unwrap());
    assert!(publisher.stats().all(|viewer| viewer.sent == 1));
    for sub in &mut receivers {
        let rx = sub.receiver();
        let unit = rx.recv_access_unit(2000).unwrap().unwrap();
        assert_eq!(unit.payload.as_slice(), data.as_ref());
        assert_eq!(unit.pts_90khz, 900);
        rx.finish_access_unit(unit, true).unwrap();
        assert_eq!(rx.pop_audio_for(900, 0).unwrap().data.len(), 3200);
        assert_eq!(sub.take_metadata().unwrap(), b"camera-A");
    }
    assert!(publisher.send_metadata(&[0; 253]).is_err());
    assert!(
        publisher
            .send_access_unit(Arc::from([]), 1000, false)
            .is_err()
    );
    let opus: Arc<[u8]> = Arc::from([0xf8, 0xff, 0xfe]);
    assert_eq!(
        publisher
            .send_audio(AudioCodec::Opus, 2400, Arc::clone(&opus))
            .unwrap(),
        4
    );
    assert_eq!(publisher.send_access_unit(data, 2400, false).unwrap(), 4);
    for sub in &mut receivers {
        let rx = sub.receiver();
        let unit = rx.recv_access_unit(2000).unwrap().unwrap();
        assert!(!unit.is_idr);
        rx.finish_access_unit(unit, true).unwrap();
        let audio = rx.pop_audio_for(2400, 0).unwrap();
        assert_eq!(audio.codec, AudioCodec::Opus);
        assert_eq!(audio.data.as_slice(), opus.as_ref());
    }
    assert!(publisher.detach(0));
    assert_eq!(
        publisher.tally(),
        Tally {
            program: false,
            preview: true
        }
    );
}

#[test]
fn subscription_rekeys_and_requires_a_fresh_picture() {
    let bound = Publisher::bind(config(9, 1), false).unwrap();
    let mut cfg = config(1, 9);
    cfg.peer_addr = Some(([127, 0, 0, 1], bound.local_port().unwrap()).into());
    let join = thread::spawn(move || Subscription::connect(cfg, false).unwrap());
    let mut sender = bound.accept().unwrap();
    let mut sub = join.join().unwrap();
    sub.request_rekey().unwrap();
    let end = Instant::now() + Duration::from_secs(3);
    loop {
        sender.poll_feedback().unwrap();
        if sender.prepare_access_unit().unwrap() {
            break;
        }
        sub.receiver().recv_access_unit(10).unwrap();
        assert!(Instant::now() < end);
    }
    sender.send_access_unit(&[1, 2, 3], 42, true).unwrap();
    let unit = sub.receiver().recv_access_unit(1000).unwrap().unwrap();
    assert_eq!(unit.pts_90khz, 42);
    sub.receiver().finish_access_unit(unit, true).unwrap();
    assert_eq!(sub.receiver().live_stats().rekeys, 1);
}
