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
    for connected in [false, true] {
        rekey_subscription(connected);
    }
}

fn rekey_subscription(connected: bool) {
    let bound = Publisher::bind(config(9, 1), false).unwrap();
    let mut cfg = config(1, 9);
    cfg.peer_addr = Some(([127, 0, 0, 1], bound.local_port().unwrap()).into());
    let join = thread::spawn(move || Subscription::connect(cfg, false).unwrap());
    let mut sender = bound.accept().unwrap();
    let mut sub = join.join().unwrap();
    if connected {
        let port = sender.local_port().unwrap();
        sender.connect_udp_peer().unwrap();
        assert_eq!(sender.local_port().unwrap(), port);
    }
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

#[test]
fn cancelled_source_and_subscription_release_their_sockets() {
    use prism_sdk::SdkError;
    use std::sync::atomic::AtomicBool;

    let cancelled = AtomicBool::new(true);
    let bound = Publisher::bind(config(9, 1), true).unwrap();
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], bound.local_port().unwrap()));
    let mut cfg = config(1, 9);
    cfg.peer_addr = Some(addr);
    assert!(matches!(
        Subscription::connect_interruptible(cfg, true, &cancelled),
        Err(SdkError::Handshake("handshake interrupted"))
    ));
    assert!(matches!(
        bound.accept_interruptible(&cancelled),
        Err(SdkError::Handshake("handshake interrupted"))
    ));
    let _again = std::net::UdpSocket::bind(addr).unwrap();
}

#[test]
fn polling_refreshes_lost_tally_and_restores_it_on_the_first_rekey_control() {
    use prism::protocol::MsgType;
    use std::net::{SocketAddr, UdpSocket};
    use std::sync::atomic::AtomicBool;

    let bound = Publisher::bind(config(9, 1), false).unwrap();
    let source = SocketAddr::from(([127, 0, 0, 1], bound.local_port().unwrap()));
    let relay = UdpSocket::bind("127.0.0.1:0").unwrap();
    relay
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut cfg = config(1, 9);
    cfg.peer_addr = Some(relay.local_addr().unwrap());
    let (confirmed, confirm) = std::sync::mpsc::channel();
    let forward = thread::spawn(move || {
        let mut viewer = None;
        let mut session = None;
        let mut dropped = 0;
        let mut rekeyed = false;
        let mut data = [0; 2048];
        for _ in 0..64 {
            let (len, from) = relay.recv_from(&mut data).unwrap();
            let packet = &data[..len];
            if from == source {
                relay.send_to(packet, viewer.unwrap()).unwrap();
                if rekeyed && packet[2] >> 4 == MsgType::DATA.0 {
                    return (relay, dropped);
                }
                continue;
            }
            viewer = Some(from);
            if packet[2] >> 4 == MsgType::CONTROL.0 {
                let sid = u32::from_be_bytes(packet[4..8].try_into().unwrap());
                let seq = u32::from_be_bytes(packet[8..12].try_into().unwrap());
                let initial = *session.get_or_insert(sid) == sid;
                // Lose the first Tally in the initial session and the
                // confirmation (keepalive zero) in the next session.
                if (initial && seq == 1) || (!initial && seq == 0) {
                    dropped += 1;
                    continue;
                }
                if !initial && !rekeyed {
                    assert_eq!(seq, 1);
                    relay.send_to(packet, source).unwrap();
                    rekeyed = true;
                    confirmed.send(()).unwrap();
                    continue;
                }
            }
            relay.send_to(packet, source).unwrap();
        }
        panic!("no rekey control");
    });

    let join = thread::spawn(move || {
        Subscription::connect_interruptible(cfg, false, &AtomicBool::new(false)).unwrap()
    });
    let tx = bound.accept_interruptible(&AtomicBool::new(false)).unwrap();
    let mut sub = join.join().unwrap();
    assert!(sub.set_tally_refresh(Some(Duration::ZERO)).is_err());
    sub.set_tally_refresh(Some(Duration::from_millis(100)))
        .unwrap();
    let value = Tally {
        program: true,
        preview: true,
    };
    sub.set_tally(value).unwrap();
    let mut publisher = Publisher::new();
    publisher.attach(tx).unwrap();
    let end = Instant::now() + Duration::from_secs(5);
    while publisher.tally() != value {
        assert!(Instant::now() < end);
        assert!(sub.receiver().recv_access_unit(25).unwrap().is_none());
    }
    // No periodic retry can mask losing the event during session reset.
    sub.set_tally_refresh(Some(Duration::from_secs(30)))
        .unwrap();
    sub.request_rekey().unwrap();
    while sub.receiver().live_stats().rekeys == 0 {
        assert!(Instant::now() < end);
        sub.receiver().recv_access_unit(25).unwrap();
    }
    confirm.recv_timeout(Duration::from_secs(2)).unwrap();
    sub.set_tally_refresh(None).unwrap();
    assert_eq!(
        publisher
            .send_access_unit(Arc::from([1, 2, 3]), 42, true)
            .unwrap(),
        1
    );
    assert!(publisher.wait_for_sent(1, Duration::from_secs(2)).unwrap());
    let (_relay, dropped) = forward.join().unwrap();
    assert_eq!(dropped, 2);
    let unit = sub.receiver().recv_access_unit(2000).unwrap().unwrap();
    assert_eq!(unit.payload, [1, 2, 3]);
    sub.receiver().finish_access_unit(unit, true).unwrap();
    assert_eq!(publisher.tally(), value);
}

#[cfg(all(feature = "jpegxs", not(debug_assertions)))]
#[test]
fn spread_and_ordinary_viewers_share_the_same_studio_picture() {
    let mut publisher = Publisher::new();
    let mut viewers = Vec::new();
    for id in 1..=2 {
        let codec = CodecKind::JpegXs(prism_sdk::JpegXsConfig::default());
        let mut server = config(9, id);
        server.codec = codec;
        server.pacing_mbps = Some(400);
        let bound = Publisher::bind(server, false).unwrap();
        let mut client = config(id, 9);
        client.codec = codec;
        client.peer_addr = Some(([127, 0, 0, 1], bound.local_port().unwrap()).into());
        let join = thread::spawn(move || Subscription::connect(client, false).unwrap());
        let mut tx = bound.accept().unwrap();
        tx.set_studio_interleaving(id == 2).unwrap();
        publisher.attach(tx).unwrap();
        viewers.push(join.join().unwrap());
    }
    let mut last = 0;
    for (id, budget) in [(0, 225_000), (1, 250_000), (2, 225_000), (3, 250_000)] {
        let picture = prism_sdk::VideoFrame::synthetic_detail_1080p(id);
        let received = thread::scope(|scope| {
            let tasks = viewers
                .iter_mut()
                .map(|v| {
                    scope.spawn(move || {
                        let rx = v.receiver();
                        rx.set_frame_policy(
                            prism_sdk::FramePolicy::DropIncomplete,
                            Duration::from_secs(2),
                        );
                        let got = rx.recv_frame(5000).unwrap().unwrap();
                        assert!(got.is_complete());
                        assert_eq!((got.frame_id, got.pts_90khz), (id, id * 1500));
                        got.frame
                    })
                })
                .collect::<Vec<_>>();
            let accepted = if id < 2 {
                publisher.send_studio(&picture, budget)
            } else {
                publisher.send_studio_with_profile(&picture, budget, prism_sdk::StudioProfile::High)
            };
            assert_eq!(accepted.unwrap(), 2);
            assert!(
                publisher
                    .wait_for_sent(u64::from(id) + 1, Duration::from_secs(5))
                    .unwrap()
            );
            tasks
                .into_iter()
                .map(|t| t.join().unwrap())
                .collect::<Vec<_>>()
        });
        assert!(received[0].eq(&received[1]));
        let counts = publisher
            .stats()
            .map(|v| {
                let stats = v.transport;
                assert_eq!(stats.strips_sent, u64::from(id + 1) * 9);
                (
                    stats.coded_bytes,
                    stats.packets_sent,
                    stats.wire_payload_bytes,
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(counts[0], counts[1]);
        assert_eq!(counts[0].0 - last, budget as u64);
        last = counts[0].0;
    }
}
