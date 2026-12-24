//! End-to-end SDK integration tests: every codec kind, external access units,
//! handshake failure, and receiver expiry of an incomplete frame.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::thread;
use std::time::Duration;

use prism_sdk::{CodecKind, KeyIdentity, Receiver, Sender, StreamConfig, VideoFrame};

fn loopback(port: u16) -> SocketAddr {
    SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port)
}

#[test]
fn synthetic_detail_preserves_the_studio_fidelity_fixture() {
    let picture = VideoFrame::synthetic_detail_1080p(0);
    assert_eq!(picture.y[339 * 1920], 3);
    // The first generator value from seed 37 is 1,075,491,648.
    assert_eq!(picture.y[340 * 1920], 68);
    assert_eq!(picture.y[660 * 1920], 0);
    assert_eq!(&picture.y[801 * 1920..][..4], &[235, 235, 235, 2]);
    assert_eq!(picture.u[120], 116);
    assert_eq!(picture.v[960 + 120], 137);
    let shifted = VideoFrame::synthetic_detail_1080p(1);
    assert_eq!(shifted.y[340 * 1920], 79);
    assert_eq!(shifted.pts_90khz, 1500);
    let wrapped = VideoFrame::synthetic_detail_1080p(u32::MAX);
    assert_eq!(wrapped.pts_90khz, u32::MAX - 1499);
}

/// Fresh identities plus their public keys, so callers never move a key
/// before reading it.
fn identities() -> (KeyIdentity, [u8; 32], KeyIdentity, [u8; 32]) {
    let tx = KeyIdentity::generate().unwrap();
    let rx = KeyIdentity::generate().unwrap();
    let (tx_pub, rx_pub) = (tx.public_key(), rx.public_key());
    (tx, tx_pub, rx, rx_pub)
}

fn nv12_fixture(pts: u32, seed: u8) -> prism_sdk::FrameBuffer {
    use prism_sdk::{ColorMatrix, ColorRange, FrameBuffer, PixelFormat, VideoFormat};
    let format = VideoFormat {
        width: 1920,
        height: 1080,
        fps_num: 60,
        fps_den: 1,
        pixel_format: PixelFormat::Nv12,
        color_matrix: ColorMatrix::Bt709,
        color_range: ColorRange::Limited,
    };
    let mut bytes = vec![0; 1920 * 1080 * 3 / 2];
    let (y, uv) = bytes.split_at_mut(1920 * 1080);
    for (row, samples) in y.as_chunks_mut::<1920>().0.iter_mut().enumerate() {
        samples.fill(seed + (row % 17) as u8);
    }
    for (row, samples) in uv.as_chunks_mut::<1920>().0.iter_mut().enumerate() {
        for (col, pair) in samples.as_chunks_mut::<2>().0.iter_mut().enumerate() {
            pair.copy_from_slice(&[
                40 + seed + ((row + col / 64) % 29) as u8,
                173 + seed + ((row * 3 + col / 64) % 29) as u8,
            ]);
        }
    }
    assert!(FrameBuffer::new(format, pts, bytes[..bytes.len() - 1].to_vec()).is_err());
    FrameBuffer::new(format, pts, bytes).unwrap()
}

#[test]
fn cancelled_handshakes_release_the_bound_port() {
    use prism_sdk::SdkError;
    use std::sync::atomic::AtomicBool;

    let (tx, tx_pub, rx, rx_pub) = identities();
    let cfg = StreamConfig::default_1080p60(loopback(0), rx, tx_pub, CodecKind::Lossless);
    let bound = Receiver::bind(cfg).unwrap();
    let addr = loopback(bound.local_port().unwrap());
    let mut cfg = StreamConfig::default_1080p60(loopback(0), tx, rx_pub, CodecKind::Lossless);
    cfg.peer_addr = Some(addr);
    let cancelled = AtomicBool::new(true);
    assert!(matches!(
        Sender::connect_interruptible(cfg, &cancelled),
        Err(SdkError::Handshake("handshake interrupted"))
    ));
    assert!(matches!(
        bound.accept_interruptible(&cancelled),
        Err(SdkError::Handshake("handshake interrupted"))
    ));
    let _rebound = std::net::UdpSocket::bind(addr).unwrap();
}

#[test]
fn lossless_udp_preserves_packed_recordings() {
    use prism_sdk::{PixelFormat, PxvReader, PxvWriter};
    use std::io::Cursor;

    const PTS: [u32; 3] = [913, 2413, 3913];
    for format in [PixelFormat::I422, PixelFormat::Nv12] {
        let mut source = Cursor::new(Vec::new());
        let mut writer =
            PxvWriter::from_writer_with_pixel_format(&mut source, 1920, 1080, 60, 1, format)
                .unwrap();
        for (index, pts) in PTS.into_iter().enumerate() {
            if format == PixelFormat::Nv12 {
                writer
                    .write_frame_buffer(&nv12_fixture(pts, index as u8))
                    .unwrap();
            } else {
                let mut frame = VideoFrame::blank(1920, 1080, pts).unwrap();
                frame.y.fill(32 + index as u8);
                frame.u.fill(79 + index as u8);
                frame.v.fill(162 - index as u8);
                writer.write_frame(&frame).unwrap();
            }
        }
        let header = writer.finish().unwrap();
        assert_eq!(header.frame_count, PTS.len() as u32);
        let source = source.into_inner();
        let mut reader = PxvReader::from_reader(source.as_slice()).unwrap();
        let (tx_id, tx_pub, rx_id, rx_pub) = identities();
        let cfg = StreamConfig::default_1080p60(loopback(0), rx_id, tx_pub, CodecKind::Lossless);
        let bound = Receiver::bind_with_pixel_format(cfg, format).unwrap();
        let mut cfg =
            StreamConfig::default_1080p60(loopback(0), tx_id, rx_pub, CodecKind::Lossless);
        cfg.peer_addr = Some(loopback(bound.local_port().unwrap()));
        cfg.pacing_mbps = Some(100);
        let receiver = thread::spawn(move || {
            let mut output = Cursor::new(Vec::new());
            let mut writer =
                PxvWriter::from_writer_with_pixel_format(&mut output, 1920, 1080, 60, 1, format)
                    .unwrap();
            let mut rx = bound.accept().unwrap();
            rx.set_frame_policy(
                prism_sdk::FramePolicy::DropIncomplete,
                Duration::from_secs(2),
            );
            for (index, pts) in PTS.into_iter().enumerate() {
                let got = rx
                    .recv_frame_buffer(2_000)
                    .unwrap()
                    .expect("missing picture");
                assert!(got.is_complete());
                assert_eq!(got.frame_id, index as u32);
                assert_eq!(got.pts_90khz, pts);
                assert_eq!(got.frame.pts_90khz(), pts);
                writer.write_frame_buffer(&got.frame).unwrap();
            }
            assert!(rx.recv_frame_buffer(0).unwrap().is_none(), "extra picture");
            assert_eq!(writer.finish().unwrap(), header);
            output.into_inner()
        });
        let mut tx = Sender::connect_with_pixel_format(cfg, format).unwrap();
        for (index, pts) in PTS.into_iter().enumerate() {
            let frame = reader
                .read_frame_buffer()
                .unwrap()
                .expect("truncated source");
            assert_eq!(frame.pts_90khz(), pts);
            assert_eq!(tx.send_frame_buffer(&frame).unwrap().frame_id, index as u32);
        }
        assert!(reader.read_frame_buffer().unwrap().is_none());
        let output = receiver.join().unwrap();
        tx.close();
        assert!(output == source, "{format:?} PXV bytes or length changed");
    }
}

#[test]
fn lossless_nv12_udp_repairs_and_holds_expected_rows_with_original_pts() {
    use prism::media::wire::header_decode;
    use prism::protocol::MsgType;
    use prism_sdk::{FramePolicy, PixelFormat};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, mpsc};

    let (tx_id, tx_pub, rx_id, rx_pub) = identities();
    let rx_cfg = StreamConfig::default_1080p60(loopback(0), rx_id, tx_pub, CodecKind::Lossless);
    let bound = Receiver::bind_with_pixel_format(rx_cfg, PixelFormat::Nv12).unwrap();
    let sink_addr = loopback(bound.local_port().unwrap());
    let proxy = std::net::UdpSocket::bind(loopback(0)).unwrap();
    let proxy_addr = proxy.local_addr().unwrap();
    proxy
        .set_read_timeout(Some(Duration::from_millis(10)))
        .unwrap();
    let done = Arc::new(AtomicBool::new(false));
    let proxy_done = Arc::clone(&done);
    let relay = thread::spawn(move || {
        let mut sender = None;
        let mut dropped = false;
        let mut packet = [0; 2048];
        while !proxy_done.load(Ordering::Acquire) {
            let Ok((len, from)) = proxy.recv_from(&mut packet) else {
                continue;
            };
            let data = &packet[..len];
            if from == sink_addr {
                if let Some(sender) = sender {
                    proxy.send_to(data, sender).unwrap();
                }
                continue;
            }
            sender = Some(from);
            if let Ok(h) = header_decode(data) {
                if h.frame_id == 0 && h.strip_id == 0 && h.msg_type == MsgType::DATA.0 && !dropped {
                    dropped = true;
                    continue;
                }
                if h.frame_id == 1
                    && h.strip_id == 8
                    && matches!(
                        MsgType(h.msg_type),
                        MsgType::DATA | MsgType::PARITY | MsgType::BURST_PARITY,
                    )
                {
                    continue;
                }
            }
            proxy.send_to(data, sink_addr).unwrap();
        }
        assert!(dropped);
    });
    let (displayed, display) = mpsc::channel();
    let recv = thread::spawn(move || {
        let mut rx = bound.accept().unwrap();
        assert!(rx.recv_frame(0).is_err());
        rx.set_frame_policy(FramePolicy::HoldPrevious, Duration::from_millis(350));
        for _ in 0..3 {
            displayed
                .send(rx.recv_frame_buffer(5000).unwrap().unwrap())
                .unwrap();
        }
    });
    let mut tx_cfg = StreamConfig::default_1080p60(loopback(0), tx_id, rx_pub, CodecKind::Lossless);
    tx_cfg.peer_addr = Some(proxy_addr);
    tx_cfg.pacing_mbps = Some(60);
    let mut tx = Sender::connect_with_pixel_format(tx_cfg, PixelFormat::Nv12).unwrap();
    assert!(
        tx.send_frame(&VideoFrame::blank(1920, 1080, 0).unwrap())
            .is_err()
    );
    let [first, second, third] = [
        nv12_fixture(913, 12),
        nv12_fixture(3021, 23),
        nv12_fixture(4078, 31),
    ];

    assert_eq!(0, tx.send_frame_buffer(&first).unwrap().frame_id);
    let received = display.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(received.is_complete());
    assert_eq!(
        (913, 0x1ff, 1),
        (
            received.pts_90khz,
            received.completed_mask,
            received.repaired_strips
        )
    );
    assert_eq!(first, received.frame);

    assert_eq!(1, tx.send_frame_buffer(&second).unwrap().frame_id);
    assert!(display.recv_timeout(Duration::from_millis(50)).is_err());
    let received = display.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(!received.is_complete());
    assert_eq!(
        (3021, 3021, 0xff, 8),
        (
            received.pts_90khz,
            received.frame.pts_90khz(),
            received.completed_mask,
            received.completed_strips,
        )
    );
    let ((y, uv), (new_y, new_uv), (old_y, old_uv)) =
        (received.frame.planes(), second.planes(), first.planes());
    assert_eq!(
        (&new_y[..944 * 1920], &old_y[944 * 1920..]),
        y.split_at(944 * 1920)
    );
    assert_eq!(
        (&new_uv[..472 * 1920], &old_uv[472 * 1920..]),
        uv.split_at(472 * 1920)
    );

    assert_eq!(2, tx.send_frame_buffer(&third).unwrap().frame_id);
    let received = display.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(received.is_complete());
    assert_eq!(third, received.frame);
    recv.join().unwrap();
    done.store(true, Ordering::Release);
    relay.join().unwrap();
}

#[test]
fn lossless_peers_with_different_pixel_formats_reject_each_other() {
    use prism::types::Status;
    use prism_sdk::{PixelFormat, SdkError};
    for (source, sink) in [
        (PixelFormat::Nv12, PixelFormat::I422),
        (PixelFormat::I422, PixelFormat::Nv12),
    ] {
        let (tx_id, tx_pub, rx_id, rx_pub) = identities();
        let rx_cfg = StreamConfig::default_1080p60(loopback(0), rx_id, tx_pub, CodecKind::Lossless);
        let bound = Receiver::bind_with_pixel_format(rx_cfg, sink).unwrap();
        let mut tx_cfg =
            StreamConfig::default_1080p60(loopback(0), tx_id, rx_pub, CodecKind::Lossless);
        tx_cfg.peer_addr = Some(loopback(bound.local_port().unwrap()));
        tx_cfg.handshake_timeout_ms = 250;
        let recv = thread::spawn(move || bound.accept());
        assert!(matches!(
            Sender::connect_with_pixel_format(tx_cfg, source),
            Err(SdkError::Handshake(_))
        ));
        assert!(matches!(
            recv.join().unwrap(),
            Err(SdkError::Protocol(Status::P3Negotiation))
        ));
    }
}

/// Sends one synthetic frame from a sender to a receiver and returns the
/// reassembled frame, exercising the full handshake, media plane and FEC path.
fn round_trip(codec: CodecKind, frame: &VideoFrame) -> prism_sdk::ReceivedFrame {
    let (tx_id, tx_pub, rx_id, rx_pub) = identities();
    let rx_cfg = StreamConfig::default_1080p60(loopback(0), rx_id, tx_pub, codec);
    let bound = Receiver::bind(rx_cfg).unwrap();
    let rx_addr = loopback(bound.local_port().unwrap());

    let mut tx_cfg = StreamConfig::default_1080p60(loopback(0), tx_id, rx_pub, codec);
    tx_cfg.peer_addr = Some(rx_addr);
    // A full RAW picture can overrun the loopback queue in a debug build.
    tx_cfg.pacing_mbps = Some(100);

    let rx_thread = thread::spawn(move || {
        let mut rx = bound.accept().unwrap();
        rx.set_frame_policy(
            prism_sdk::FramePolicy::DropIncomplete,
            Duration::from_secs(2),
        );
        // Raw must send the full uncompressed picture on shared debug runners.
        let timeout_ms = if codec == CodecKind::Raw {
            5_000
        } else {
            2_000
        };
        let got = rx.recv_frame(timeout_ms).unwrap().unwrap_or_else(|| {
            panic!("expected {codec:?} frame; receiver stats: {:?}", rx.stats())
        });
        rx.close();
        got
    });

    let mut tx = Sender::connect(tx_cfg).unwrap();
    tx.send_frame(frame).unwrap();
    let got = rx_thread.join().unwrap();
    tx.close();
    got
}

#[test]
fn raw_codec_round_trip_is_lossless() {
    let src = VideoFrame::synthetic_1080p(0);
    let got = round_trip(CodecKind::Raw, &src);
    assert!(got.is_complete());
    assert_eq!(0, got.frame.quality_against(&src).3);
}

#[test]
fn split_blocks_round_trip_is_lossless() {
    let src = VideoFrame::synthetic_1080p(0);
    let got = round_trip(CodecKind::SplitBlocks, &src);
    assert!(got.is_complete());
    assert_eq!(0, got.frame.quality_against(&src).3);
}

#[test]
fn radix10_round_trip_is_lossless() {
    let src = VideoFrame::synthetic_1080p(0);
    let got = round_trip(CodecKind::Radix10, &src);
    assert!(got.is_complete());
    assert_eq!(0, got.frame.quality_against(&src).3);
}

#[test]
fn external_access_unit_round_trip_after_receiver_pauses() {
    let (tx_id, tx_pub, rx_id, rx_pub) = identities();
    let codec = CodecKind::External {
        profile: prism_sdk::CodecProfile::Avc422,
        geometry_id: prism_sdk::GeometryId::EvenRowBoundaries,
        pixel_format: prism_sdk::PixelFormat::I422,
        max_unit_bytes: 1 << 20,
    };
    let rx_cfg = StreamConfig::default_1080p60(loopback(0), rx_id, tx_pub, codec);
    let bound = Receiver::bind(rx_cfg).unwrap();
    let rx_addr = loopback(bound.local_port().unwrap());

    let mut tx_cfg = StreamConfig::default_1080p60(loopback(0), tx_id, rx_pub, codec);
    tx_cfg.peer_addr = Some(rx_addr);

    let (queued, pause_receive) = std::sync::mpsc::channel();
    let rx_thread = thread::spawn(move || {
        let mut rx = bound.accept().unwrap();
        pause_receive.recv_timeout(Duration::from_secs(2)).unwrap();
        thread::sleep(Duration::from_millis(5100));
        let au = rx.recv_access_unit(0).unwrap().expect("queued access unit");
        rx.close();
        au
    });

    let mut tx = Sender::connect(tx_cfg).unwrap();
    let payload = vec![0x42u8; 4096];
    tx.send_access_unit(&payload, 900, true).unwrap();
    queued.send(()).unwrap();
    let au = rx_thread.join().unwrap();
    tx.close();
    assert_eq!(payload, au.payload);
    assert!(au.is_idr);
}

#[test]
fn restart_ignores_old_control_and_delivers_media_that_confirms_the_handshake() {
    use prism::protocol::{MsgType, P2_HEADER_SIZE};
    use prism_sdk::{CodecProfile, GeometryId, PixelFormat};
    let (tx, tx_pub, rx, rx_pub) = identities();
    let kind = CodecKind::External {
        profile: CodecProfile::Avc422,
        geometry_id: GeometryId::EvenRowBoundaries,
        pixel_format: PixelFormat::Nv12,
        max_unit_bytes: 16_384,
    };
    let bound =
        Receiver::bind(StreamConfig::default_1080p60(loopback(0), rx, tx_pub, kind)).unwrap();
    let addr = loopback(bound.local_port().unwrap());
    let relay = std::net::UdpSocket::bind(loopback(0)).unwrap();
    relay
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    let mut cfg = StreamConfig::default_1080p60(loopback(0), tx, rx_pub, kind);
    cfg.peer_addr = Some(relay.local_addr().unwrap());
    cfg.handshake_timeout_ms = 3000;
    // A late control can reach a newly rebound port, before any HELLO.
    let mut old = [0; P2_HEADER_SIZE + 16];
    old[..3].copy_from_slice(b"P2\x66");
    // Its session ID begins with the numeric HELLO_RETRY subtype.
    old[4] = 3;
    relay.send_to(&old, addr).unwrap();
    let receiver = thread::spawn(move || {
        let mut rx = bound.accept().unwrap();
        rx.recv_access_unit(1500)
            .unwrap()
            .expect("lost first picture")
    });
    let forward = thread::spawn(move || {
        let mut packet = [0; 2048];
        let mut source = None;
        let mut dropped = 0;
        for _ in 0..32 {
            let (n, from) = relay.recv_from(&mut packet).unwrap();
            if from == addr {
                relay.send_to(&packet[..n], source.unwrap()).unwrap();
                continue;
            }
            if source.is_none() {
                // Reusing the initiator port can also leave stale P2 control
                // in front of the actual cookie challenge or response.
                relay.send_to(&old, from).unwrap();
            }
            source = Some(from);
            match MsgType(packet[2] >> 4) {
                MsgType::CONTROL => dropped += 1,
                MsgType::DATA => {
                    // Forward only the data packet. A repair must not mask loss.
                    relay.send_to(&packet[..n], addr).unwrap();
                    // Keep the port bound until the sender also flushes
                    // parity. Windows can report a closed UDP destination.
                    return (dropped, relay);
                }
                _ => {
                    relay.send_to(&packet[..n], addr).unwrap();
                }
            }
        }
        panic!("no picture");
    });
    let mut sender = Sender::connect(cfg).unwrap();
    sender.send_access_unit(b"picture", 2345, true).unwrap();
    let (dropped, _relay) = forward.join().unwrap();
    assert!(dropped > 0);
    let au = receiver.join().unwrap();
    assert_eq!((au.frame_id, au.pts_90khz, au.is_idr), (0, 2345, true));
    assert_eq!(au.payload, b"picture");
    assert!(!au.repaired);
}

#[test]
fn external_session_survives_idle_then_times_out_and_can_reconnect() {
    use prism_sdk::{CodecProfile, FecMode, GeometryId, PixelFormat, SdkError};
    use std::time::Instant;

    let sender_identity = || KeyIdentity::from_secret_bytes([3; 32]);
    let receiver_identity = || KeyIdentity::from_secret_bytes([5; 32]);
    let codec = |max_unit_bytes| CodecKind::External {
        profile: CodecProfile::Avc422,
        geometry_id: GeometryId::EvenRowBoundaries,
        pixel_format: PixelFormat::Nv12,
        max_unit_bytes,
    };
    let max_unit = 512 * 2046;
    let receiver_config = |addr| {
        let mut config = StreamConfig::default_1080p60(
            addr,
            receiver_identity(),
            sender_identity().public_key(),
            codec(max_unit),
        );
        config.mtu_width = 512;
        config.fec = FecMode::StripXor;
        config
    };
    let bound = Receiver::bind(receiver_config(loopback(0))).unwrap();
    let addr = loopback(bound.local_port().unwrap());
    let sender_config = || {
        let mut config = StreamConfig::default_1080p60(
            loopback(0),
            sender_identity(),
            receiver_identity().public_key(),
            codec(1 << 20),
        );
        config.peer_addr = Some(addr);
        config.fec = FecMode::StripXor;
        config
    };
    let expected = [0x42; 1100];
    let receiver = thread::spawn(move || {
        let mut rx = bound.accept().unwrap();
        assert_eq!(rx.negotiated_mtu_width(), 512);
        let limit = Instant::now() + Duration::from_secs(8);
        let unit = loop {
            assert!(Instant::now() < limit, "receiver timed out during idle");
            if let Some(unit) = rx.recv_access_unit(50).unwrap() {
                break unit;
            }
        };
        assert_eq!((0, 900), (unit.frame_id, unit.pts_90khz));
        assert_eq!(expected, unit.payload.as_slice());
        let limit = Instant::now() + Duration::from_secs(7);
        loop {
            assert!(Instant::now() < limit, "silent sender did not time out");
            match rx.recv_access_unit(50) {
                Ok(None) => {}
                Err(SdkError::Closed) => break,
                other => panic!("unexpected receiver result: {other:?}"),
            }
        }
    });
    let mut sender = Sender::connect(sender_config()).unwrap();
    let idle_until = Instant::now() + Duration::from_millis(5300);
    while Instant::now() < idle_until {
        sender.poll_feedback().unwrap();
        thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(sender.negotiated_mtu_width(), 512);
    assert_eq!(max_unit as usize, sender.max_access_unit_bytes());
    let too_large = vec![0; max_unit as usize + 1];
    assert!(matches!(
        sender.send_access_unit(&too_large, 0, true),
        Err(SdkError::InvalidConfig(_))
    ));
    let sent = sender.send_access_unit(&expected, 900, true).unwrap();
    assert_eq!((0, 4), (sent.frame_id, sent.packets_sent));
    receiver.join().unwrap();
    sender.close();

    let bound = Receiver::bind(receiver_config(addr)).unwrap();
    let receiver = thread::spawn(move || bound.accept().unwrap().recv_access_unit(2000).unwrap());
    let mut sender = Sender::connect(sender_config()).unwrap();
    sender.send_access_unit(&expected, 2760, true).unwrap();
    let unit = receiver
        .join()
        .unwrap()
        .expect("missing frame after restart");
    assert_eq!((0, 2760), (unit.frame_id, unit.pts_90khz));
    assert_eq!(expected, unit.payload.as_slice());
}

#[test]
fn handshake_fails_on_wrong_peer_key() {
    let (tx_id, tx_pub, rx_id, _rx_pub) = identities();
    let (_, wrong_pub, _, _) = identities();
    let codec = CodecKind::Lossless;

    let rx_cfg = StreamConfig::default_1080p60(loopback(0), rx_id, tx_pub, codec);
    let bound = Receiver::bind(rx_cfg).unwrap();
    let rx_addr = loopback(bound.local_port().unwrap());

    // Sender expects a different receiver key than the one listening.
    let mut tx_cfg = StreamConfig::default_1080p60(loopback(0), tx_id, wrong_pub, codec);
    tx_cfg.peer_addr = Some(rx_addr);
    tx_cfg.handshake_timeout_ms = 500;

    // The `Receiver` is `!Send`, so accept inside the thread and return only a bool.
    let rx_thread = thread::spawn(move || bound.accept().is_err());
    let tx = Sender::connect(tx_cfg);
    assert!(
        tx.is_err(),
        "sender must not establish a session with the wrong key"
    );
    // The receiver either rejects the failed handshake or times out.
    assert!(rx_thread.join().unwrap());
}

#[test]
fn burst_fec_falls_back_when_the_peer_is_xor_only() {
    let (tx_id, tx_pub, rx_id, rx_pub) = identities();
    let codec = CodecKind::Lossless;
    let mut rx_cfg = StreamConfig::default_1080p60(loopback(0), rx_id, tx_pub, codec);
    rx_cfg.fec = prism_sdk::FecMode::StripXor;
    let bound = Receiver::bind(rx_cfg).unwrap();
    let rx_addr = loopback(bound.local_port().unwrap());

    // The sender keeps its burst default; the receiver advertises XOR only.
    let mut tx_cfg = StreamConfig::default_1080p60(loopback(0), tx_id, rx_pub, codec);
    tx_cfg.peer_addr = Some(rx_addr);

    let rx_thread = thread::spawn(move || {
        let mut rx = bound.accept().unwrap();
        rx.set_frame_policy(
            prism_sdk::FramePolicy::DropIncomplete,
            Duration::from_secs(2),
        );
        let got = rx.recv_frame(2000).unwrap().expect("expected frame");
        rx.close();
        got
    });

    let mut tx = Sender::connect(tx_cfg).unwrap();
    tx.send_frame(&VideoFrame::synthetic_1080p(0)).unwrap();
    let got = rx_thread.join().unwrap();
    tx.close();
    assert!(got.is_complete());
}

#[test]
fn zero_timeout_recv_frame_still_polls_queued_datagrams() {
    let (tx_id, tx_pub, rx_id, rx_pub) = identities();
    let codec = CodecKind::Lossless;
    let rx_cfg = StreamConfig::default_1080p60(loopback(0), rx_id, tx_pub, codec);
    let bound = Receiver::bind(rx_cfg).unwrap();
    let rx_addr = loopback(bound.local_port().unwrap());

    let mut tx_cfg = StreamConfig::default_1080p60(loopback(0), tx_id, rx_pub, codec);
    tx_cfg.peer_addr = Some(rx_addr);

    let rx_thread = thread::spawn(move || {
        let mut rx = bound.accept().unwrap();
        rx.set_frame_policy(
            prism_sdk::FramePolicy::DropIncomplete,
            Duration::from_secs(2),
        );
        for _ in 0..2000 {
            if let Some(frame) = rx.recv_frame(0).unwrap()
                && frame.is_complete()
            {
                rx.close();
                return frame;
            }
            thread::sleep(Duration::from_millis(1));
        }
        panic!("zero-timeout polling never delivered a strip");
    });

    let mut tx = Sender::connect(tx_cfg).unwrap();
    tx.send_frame(&VideoFrame::synthetic_1080p(0)).unwrap();
    let got = rx_thread.join().unwrap();
    tx.close();
    assert!(got.is_complete());
}

#[test]
fn incomplete_frame_expires_and_reports_stats() {
    let (tx_id, tx_pub, rx_id, rx_pub) = identities();
    let codec = CodecKind::Lossless;
    let rx_cfg = StreamConfig::default_1080p60(loopback(0), rx_id, tx_pub, codec);
    let bound = Receiver::bind(rx_cfg).unwrap();
    let rx_addr = loopback(bound.local_port().unwrap());

    // Drop 30% of packets: enough that some frame cannot be completed even
    // with FEC, so the expiry path runs while the stream keeps flowing.
    let mut tx_cfg = StreamConfig::default_1080p60(loopback(0), tx_id, rx_pub, codec);
    tx_cfg.peer_addr = Some(rx_addr);
    tx_cfg.drop_rate = 0.3;
    tx_cfg.pacing_mbps = Some(100);

    let rx_thread = thread::spawn(move || {
        let mut rx = bound.accept().unwrap();
        loop {
            match rx.recv_frame(200) {
                Ok(Some(_) | None) => {}
                Err(prism_sdk::SdkError::Closed) => break,
                Err(e) => panic!("unexpected receiver error: {e}"),
            }
        }
        let st = rx.stats();
        rx.close();
        st
    });

    let mut tx = Sender::connect(tx_cfg).unwrap();
    for i in 0..4u32 {
        tx.send_frame(&VideoFrame::synthetic_1080p(i)).unwrap();
    }
    let stats = rx_thread.join().unwrap();
    tx.close();
    assert!(
        stats.strips_expired > 0,
        "expected expired strips under loss, got {stats:?}"
    );
}

#[test]
fn key_identity_save_load_and_debug_redacts_secrets() {
    let dir = std::env::temp_dir().join(format!("prism-sdk-keytest-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let path = dir.join("device.key");

    let created = KeyIdentity::load_or_generate(&path).unwrap();
    let loaded = prism_sdk::config::KeyIdentity::load_or_generate(&path).unwrap();
    assert_eq!(created.public_key(), loaded.public_key());
    let public = loaded.public_hex();
    assert_eq!(
        prism_sdk::parse_public_key_hex(&public).unwrap(),
        created.public_key()
    );
    assert_eq!(
        prism_sdk::config::parse_public_key_hex(&public).unwrap(),
        created.public_key()
    );
    let synthetic = "ab".repeat(32);
    assert_eq!(*prism_sdk::parse_psk_hex(&synthetic).unwrap(), [0xab; 32]);
    assert_eq!(
        *prism_sdk::config::parse_psk_hex(&synthetic).unwrap(),
        [0xab; 32]
    );

    let cfg = StreamConfig::default_1080p60(
        loopback(0),
        created,
        loaded.public_key(),
        CodecKind::Lossless,
    );
    let dbg = format!("{cfg:?}");
    assert!(dbg.contains("local_fingerprint"));
    assert!(!dbg.contains(loaded.secret_hex().as_str()));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn external_codec_allows_non_1080p_and_rejects_recv_frame() {
    let (tx_id, tx_pub, rx_id, rx_pub) = identities();
    let codec = CodecKind::External {
        profile: prism_sdk::CodecProfile::Avc422,
        geometry_id: prism_sdk::GeometryId::EvenRowBoundaries,
        pixel_format: prism_sdk::PixelFormat::Nv12,
        max_unit_bytes: 1 << 20,
    };
    let mut rx_cfg = StreamConfig::default_1080p60(loopback(0), rx_id, tx_pub, codec);
    rx_cfg.width = 1280;
    rx_cfg.height = 720;
    let bound = Receiver::bind(rx_cfg).unwrap();
    let rx_addr = loopback(bound.local_port().unwrap());

    let mut tx_cfg = StreamConfig::default_1080p60(loopback(0), tx_id, rx_pub, codec);
    tx_cfg.width = 1280;
    tx_cfg.height = 720;
    tx_cfg.peer_addr = Some(rx_addr);

    let rx_thread = thread::spawn(move || {
        let mut rx = bound.accept().unwrap();
        let wrong_call = rx.recv_frame(100);
        assert!(matches!(
            wrong_call,
            Err(prism_sdk::SdkError::InvalidConfig(_))
        ));
        let au = rx.recv_access_unit(1000).unwrap().expect("expected au");
        rx.close();
        au
    });

    let mut tx = Sender::connect(tx_cfg).unwrap();
    tx.send_access_unit(&[0xAB; 512], 900, true).unwrap();
    let au = rx_thread.join().unwrap();
    tx.close();
    assert_eq!(au.payload.len(), 512);
    assert_eq!(au.pts_90khz, 900);
}

#[test]
fn handshake_recovers_from_dropped_first_hello() {
    let (tx_id, tx_pub, rx_id, rx_pub) = identities();
    let codec = CodecKind::Lossless;

    let rx_cfg = StreamConfig::default_1080p60(loopback(0), rx_id, tx_pub, codec);
    let bound = Receiver::bind(rx_cfg).unwrap();
    let rx_addr = loopback(bound.local_port().unwrap());

    // Proxy socket drops the very first HELLO_INIT datagram, forcing Sender::connect
    // to rely on session.tick() retransmission.
    let proxy = std::net::UdpSocket::bind(loopback(0)).unwrap();
    let proxy_addr = proxy.local_addr().unwrap();
    proxy
        .set_read_timeout(Some(std::time::Duration::from_millis(1000)))
        .unwrap();

    let proxy_thread = thread::spawn(move || {
        let mut buf = [0u8; 2048];
        let mut sender_addr = None;
        let mut dropped_first = false;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while std::time::Instant::now() < deadline {
            match proxy.recv_from(&mut buf) {
                Ok((len, from)) => {
                    if from == rx_addr {
                        if let Some(tx_addr) = sender_addr {
                            let _ = proxy.send_to(&buf[..len], tx_addr);
                        }
                    } else {
                        sender_addr = Some(from);
                        if !dropped_first {
                            dropped_first = true;
                            continue;
                        }
                        let _ = proxy.send_to(&buf[..len], rx_addr);
                    }
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    break;
                }
                Err(_) => break,
            }
        }
    });

    let rx_thread = thread::spawn(move || {
        let rx = bound.accept().unwrap();
        rx.close();
    });

    let mut tx_cfg = StreamConfig::default_1080p60(loopback(0), tx_id, rx_pub, codec);
    tx_cfg.peer_addr = Some(proxy_addr);
    tx_cfg.handshake_timeout_ms = 2_500;
    let tx = Sender::connect(tx_cfg).expect("retransmit should recover handshake");
    tx.close();
    rx_thread.join().unwrap();
    proxy_thread.join().unwrap();
}

#[test]
fn decode_failure_requests_recovery_before_next_send() {
    let (tx_id, tx_pub, rx_id, rx_pub) = identities();
    let codec = CodecKind::External {
        profile: prism_sdk::CodecProfile::Hevc422,
        geometry_id: prism_sdk::GeometryId::EvenRowBoundaries,
        pixel_format: prism_sdk::PixelFormat::I422,
        max_unit_bytes: 1 << 20,
    };
    let bound = Receiver::bind(StreamConfig::default_1080p60(
        loopback(0),
        rx_id,
        tx_pub,
        codec,
    ))
    .unwrap();
    let mut tx_cfg = StreamConfig::default_1080p60(loopback(0), tx_id, rx_pub, codec);
    tx_cfg.peer_addr = Some(loopback(bound.local_port().unwrap()));
    let (reported, failure) = std::sync::mpsc::channel();
    let (repeat, recovery) = std::sync::mpsc::channel();
    let rx_thread = thread::spawn(move || {
        let mut rx = bound.accept().unwrap();
        let au = rx.recv_access_unit(1000).unwrap().unwrap();
        let failed_frame = au.frame_id;
        rx.finish_access_unit(au, false).unwrap();
        reported.send(()).unwrap();
        recovery.recv_timeout(Duration::from_secs(2)).unwrap();
        rx.send_feedback(failed_frame).unwrap();
        reported.send(()).unwrap();
        let au = rx.recv_access_unit(1000).unwrap().unwrap();
        assert_eq!(au.payload, [2]);
        rx.finish_access_unit(au, true).unwrap();
    });
    let mut tx = Sender::connect(tx_cfg).unwrap();
    tx.send_access_unit(&[1], 0, true).unwrap();
    failure.recv_timeout(Duration::from_secs(2)).unwrap();
    wait_for_feedback(&mut tx, 1);
    assert!(tx.take_idr_requested());
    tx.send_access_unit(&[2], 1500, true).unwrap();
    repeat.send(()).unwrap();
    failure.recv_timeout(Duration::from_secs(2)).unwrap();
    wait_for_feedback(&mut tx, 2);
    assert!(!tx.take_idr_requested());
    rx_thread.join().unwrap();
}

fn wait_for_feedback(tx: &mut Sender, count: u64) {
    let deadline = std::time::Instant::now() + Duration::from_secs(1);
    while tx.stats().feedback_received < count {
        assert!(
            std::time::Instant::now() < deadline,
            "missing feedback {count}"
        );
        tx.poll_feedback().unwrap();
        thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn frame_polling_keeps_older_picture_until_missing_strip_arrives() {
    delayed_strip_round_trip(false, CodecKind::Lossless);
}

#[test]
fn hold_previous_at_display_deadline_and_discard_late_strip() {
    delayed_strip_round_trip(true, CodecKind::Lossless);
}

#[cfg(all(feature = "jpegxs", not(debug_assertions)))]
#[test]
fn studio_preserves_the_missing_strip_from_the_last_displayed_picture() {
    delayed_strip_round_trip(true, CodecKind::JpegXs(prism_sdk::JpegXsConfig::default()));
}

fn delayed_strip_round_trip(hold_previous: bool, codec: CodecKind) {
    use prism::media::wire::header_decode;
    use prism::protocol::MsgType;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, mpsc};

    let (tx_id, tx_pub, rx_id, rx_pub) = identities();
    let bound = Receiver::bind(StreamConfig::default_1080p60(
        loopback(0),
        rx_id,
        tx_pub,
        codec,
    ))
    .unwrap();
    let receiver_addr = loopback(bound.local_port().unwrap());
    let proxy = std::net::UdpSocket::bind(loopback(0)).unwrap();
    proxy
        .set_read_timeout(Some(Duration::from_millis(5)))
        .unwrap();
    let mut tx_cfg = StreamConfig::default_1080p60(loopback(0), tx_id, rx_pub, codec);
    tx_cfg.peer_addr = Some(proxy.local_addr().unwrap());
    tx_cfg.pacing_mbps = Some(if codec.parallel_strips() { 150 } else { 40 });

    let held_frame = u32::from(hold_previous);
    let later_frame = held_frame + 1;
    let finished = Arc::new(AtomicBool::new(false));
    let proxy_finished = Arc::clone(&finished);
    let (held_ready, held_notice) = mpsc::channel();
    let (release, released) = mpsc::channel();
    let (prime_ready, primed) = mpsc::channel();
    let proxy_thread = thread::spawn(move || {
        let mut sender = None;
        let mut deferred: Vec<Box<[u8]>> = Vec::new();
        let mut holding = true;
        let mut signalled = false;
        let mut buffer = [0u8; 2048];
        while !proxy_finished.load(Ordering::Acquire) {
            if holding && released.try_recv().is_ok() {
                for packet in deferred.drain(..) {
                    proxy.send_to(&packet, receiver_addr).unwrap();
                }
                holding = false;
            }
            let Ok((len, peer)) = proxy.recv_from(&mut buffer) else {
                continue;
            };
            let packet = &buffer[..len];
            if peer == receiver_addr {
                if let Some(sender) = sender {
                    proxy.send_to(packet, sender).unwrap();
                }
                continue;
            }
            sender = Some(peer);
            if holding
                && let Ok(header) = header_decode(packet)
                && matches!(
                    MsgType(header.msg_type),
                    MsgType::DATA | MsgType::PARITY | MsgType::BURST_PARITY
                )
            {
                if header.frame_id == held_frame && header.strip_id == 8 {
                    deferred.push(packet.to_vec().into_boxed_slice());
                    continue;
                }
                if header.frame_id == later_frame
                    && header.strip_id == 8
                    && header.msg_type == MsgType::BURST_PARITY.0
                    && !signalled
                {
                    held_ready.send(()).unwrap();
                    signalled = true;
                }
            }
            proxy.send_to(packet, receiver_addr).unwrap();
        }
    });

    let rx_thread = thread::spawn(move || {
        let mut rx = bound.accept().unwrap();
        rx.set_frame_policy(
            if hold_previous {
                prism_sdk::FramePolicy::HoldPrevious
            } else {
                prism_sdk::FramePolicy::DropIncomplete
            },
            Duration::from_secs(5),
        );
        let previous = if hold_previous {
            let frame = rx.recv_frame(3000).unwrap().unwrap();
            assert!(frame.is_complete());
            rx.set_frame_policy(prism_sdk::FramePolicy::HoldPrevious, Duration::from_secs(2));
            prime_ready.send(()).unwrap();
            Some(frame.frame)
        } else {
            None
        };
        // Keep the socket drained during slow unoptimized encoding and check
        // that neither a poll nor a newer frame publishes the partial picture.
        let end = std::time::Instant::now() + Duration::from_secs(5);
        while held_notice.try_recv().is_err() {
            assert!(
                std::time::Instant::now() < end,
                "relay never delivered the later frame"
            );
            assert!(rx.recv_frame(10).unwrap().is_none());
        }
        assert!(rx.recv_frame(0).unwrap().is_none());
        if let Some(previous) = previous {
            let partial = rx.recv_frame(3000).unwrap().unwrap();
            assert_eq!(held_frame, partial.frame_id);
            assert_eq!(8, partial.completed_strips);
            let geom = codec.geometry_id();
            let (_, actual) = partial.frame.strip_view(geom, 8).unwrap();
            let (_, expected) = previous.strip_view(geom, 8).unwrap();
            assert_eq!(
                (expected.y, expected.u, expected.v),
                (actual.y, actual.u, actual.v)
            );
            release.send(()).unwrap();
        } else {
            release.send(()).unwrap();
            let first = rx.recv_frame(3000).unwrap().unwrap();
            assert_eq!(held_frame, first.frame_id);
            assert!(first.is_complete());
        }
        let later = rx.recv_frame(3000).unwrap().unwrap();
        assert_eq!(later_frame, later.frame_id);
        assert!(later.is_complete());
        assert!(rx.recv_frame(0).unwrap().is_none());
    });

    let mut tx = Sender::connect(tx_cfg).unwrap();
    #[cfg(feature = "jpegxs")]
    if codec.parallel_strips() {
        tx.enable_studio(225_000).unwrap();
    }
    for frame in 0..=later_frame {
        tx.send_frame(&VideoFrame::synthetic_1080p(frame)).unwrap();
        if hold_previous && frame == 0 {
            primed.recv_timeout(Duration::from_secs(4)).unwrap();
        }
    }
    let result = rx_thread.join();
    finished.store(true, Ordering::Release);
    proxy_thread.join().unwrap();
    result.unwrap();
}

#[test]
fn adaptive_keyframe_arrives_before_expiry_without_raising_steady_pacing() {
    let (tx_id, tx_pub, rx_id, rx_pub) = identities();
    let codec = CodecKind::External {
        profile: prism_sdk::CodecProfile::Hevc422,
        geometry_id: prism_sdk::GeometryId::EvenRowBoundaries,
        pixel_format: prism_sdk::PixelFormat::I422,
        max_unit_bytes: 1 << 20,
    };
    let mut receiver_config = StreamConfig::default_1080p60(loopback(0), rx_id, tx_pub, codec);
    receiver_config.pacing_mbps = Some(100);
    let bound = Receiver::bind(receiver_config).unwrap();
    let mut sender_config = StreamConfig::default_1080p60(loopback(0), tx_id, rx_pub, codec);
    sender_config.pacing_mbps = Some(100);
    sender_config.peer_addr = Some(loopback(bound.local_port().unwrap()));
    let rx = thread::spawn(move || {
        let mut rx = bound.accept().unwrap();
        // Leave runner scheduling headroom while staying below the time needed
        // to send this keyframe at the steady pacing rate.
        rx.set_frame_policy(
            prism_sdk::FramePolicy::DropIncomplete,
            Duration::from_millis(250),
        );
        let keyframe = rx
            .recv_access_unit(2000)
            .unwrap()
            .unwrap_or_else(|| panic!("keyframe before display expiry: {:?}", rx.stats()));
        assert!(keyframe.is_idr);
        assert_eq!(vec![0x5a; 400_000], keyframe.payload);
        rx.report_decode(keyframe.frame_id, 0, true).unwrap();
        let delta = rx
            .recv_access_unit(2000)
            .unwrap()
            .expect("decodable successor");
        assert!(!delta.is_idr);
        assert_eq!([0xab; 256], delta.payload.as_slice());
        rx.report_decode(delta.frame_id, 0, true).unwrap();
    });

    let mut tx = Sender::connect(sender_config).unwrap();
    tx.enable_rate_control(prism_sdk::RateControlConfig {
        min_mbps: 6,
        target_mbps: 8,
        max_mbps: 12,
        latency_budget: Duration::from_millis(40),
    })
    .unwrap();
    let before = tx.active_pacing_mbps().unwrap();
    tx.send_access_unit(&vec![0x5a; 400_000], 0, true).unwrap();
    assert_eq!(Some(95), tx.last_access_unit_pacing_mbps());
    assert!(tx.active_pacing_mbps().unwrap() <= before);
    tx.send_access_unit(&[0xab; 256], 3600, false).unwrap();
    rx.join().unwrap();
}

/// Verify that the default display budget delivers consecutive lossless pictures.
#[test]
fn software_codec_delivers_every_frame_with_the_default_budget() {
    let frames = [0, 1, 2].map(|index| {
        // Limit the encoder workload on Windows debug runners.
        if cfg!(all(windows, debug_assertions)) {
            VideoFrame::blank(1920, 1080, index * 1_500).unwrap()
        } else {
            VideoFrame::synthetic_1080p(index)
        }
    });
    let (tx_id, tx_pub, rx_id, rx_pub) = identities();
    let codec = CodecKind::Lossless;
    let rx_cfg = StreamConfig::default_1080p60(loopback(0), rx_id, tx_pub, codec);
    let bound = Receiver::bind(rx_cfg).unwrap();
    let rx_addr = loopback(bound.local_port().unwrap());

    let rx_thread = thread::spawn(move || {
        let mut rx = bound.accept().unwrap();
        let mut complete = Vec::new();
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        while complete.len() < 3 && std::time::Instant::now() < deadline {
            match rx.recv_frame(200) {
                Ok(Some(frame)) if frame.is_complete() => {
                    complete.push((frame.frame_id, frame.pts_90khz));
                }
                Ok(_) => {}
                Err(prism_sdk::SdkError::Closed) => break,
                Err(e) => panic!("unexpected receiver error: {e}"),
            }
        }
        let stats = rx.stats();
        rx.close();
        (complete, stats)
    });

    let mut tx_cfg = StreamConfig::default_1080p60(loopback(0), tx_id, rx_pub, codec);
    tx_cfg.peer_addr = Some(rx_addr);
    tx_cfg.pacing_mbps = Some(600);
    let mut tx = Sender::connect(tx_cfg).unwrap();
    let reports = frames.each_ref().map(|frame| {
        let start = std::time::Instant::now();
        let report = tx.send_frame(frame).unwrap();
        (start.elapsed(), report)
    });
    let (complete, stats) = rx_thread.join().unwrap();
    tx.close();
    assert_eq!(
        [(0, 0), (1, 1_500), (2, 3_000)],
        complete.as_slice(),
        "send durations and reports: {reports:?}; receiver stats: {stats:?}"
    );
}

#[test]
fn live_receiver_reuses_i422_storage_across_rekey() {
    let (tx, tx_pub, rx, rx_pub) = identities();
    let codec = CodecKind::Lossless;
    let bound = Receiver::bind(StreamConfig::default_1080p60(
        loopback(0),
        rx,
        tx_pub,
        codec,
    ))
    .unwrap();
    let mut cfg = StreamConfig::default_1080p60(loopback(0), tx, rx_pub, codec);
    cfg.peer_addr = Some(loopback(bound.local_port().unwrap()));
    let (ack, done) = std::sync::mpsc::channel();
    let handle = thread::spawn(move || {
        let mut receiver = bound.accept().unwrap();
        receiver.set_live_deadline(Duration::from_secs(2)).unwrap();
        assert!(receiver.set_live_deadline(Duration::ZERO).is_err());
        let first = receiver.recv_frame_buffer(5000).unwrap().unwrap();
        assert!(first.is_complete());
        assert_eq!(
            first.frame.as_bytes(),
            VideoFrame::synthetic_1080p(0).to_tight_i422()
        );
        let ptr = first.frame.as_bytes().as_ptr();
        receiver.recycle_frame_buffer(first.frame).unwrap();
        ack.send(()).unwrap();
        let second = receiver.recv_frame_buffer(5000).unwrap().unwrap();
        assert_eq!(second.frame.as_bytes().as_ptr(), ptr);
        assert_eq!(
            second.frame.as_bytes(),
            VideoFrame::synthetic_1080p(1).to_tight_i422()
        );
        assert_eq!((second.frame_id, second.pts_90khz), (1, 1500));
        assert_eq!(receiver.live_stats().expired_frames, 0);
        assert_eq!(receiver.live_stats().rekeys, 1);
        assert_eq!(receiver.live_stats().pool_hits, 1);
        assert_eq!(receiver.stats().strips_completed, 18);
    });
    let mut sender = Sender::connect(cfg).unwrap();
    let sid = sender.session_id().unwrap();
    sender.send_frame(&VideoFrame::synthetic_1080p(0)).unwrap();
    done.recv_timeout(Duration::from_secs(8)).unwrap();
    sender.request_rekey().unwrap();
    let until = std::time::Instant::now() + Duration::from_secs(4);
    while sender.session_id().unwrap() == sid {
        assert!(std::time::Instant::now() < until);
        sender.poll_feedback().unwrap();
        thread::sleep(Duration::from_millis(1));
    }
    sender.send_frame(&VideoFrame::synthetic_1080p(1)).unwrap();
    handle.join().unwrap();
}

#[cfg(all(feature = "jpegxs", not(debug_assertions)))]
#[test]
fn studio_enforces_frame_budget_and_keeps_pts() {
    let (tx, tx_pub, rx, rx_pub) = identities();
    let codec = CodecKind::JpegXs(prism_sdk::JpegXsConfig::default());
    let bound = Receiver::bind(StreamConfig::default_1080p60(
        loopback(0),
        rx,
        tx_pub,
        codec,
    ))
    .unwrap();
    let mut cfg = StreamConfig::default_1080p60(loopback(0), tx, rx_pub, codec);
    cfg.peer_addr = Some(loopback(bound.local_port().unwrap()));
    let handle = thread::spawn(move || {
        let mut receiver = bound.accept().unwrap();
        receiver.set_frame_policy(
            prism_sdk::FramePolicy::DropIncomplete,
            Duration::from_secs(10),
        );
        for id in 0..2 {
            let got = receiver.recv_frame(20000).unwrap().unwrap();
            assert!(got.is_complete());
            assert_eq!((got.frame_id, got.pts_90khz), (id, id * 1500));
            assert_eq!(got.frame.y.len(), 1920 * 1080);
        }
    });
    let mut sender = Sender::connect(cfg).unwrap();
    assert!(sender.set_studio_interleaving(true).is_err());
    assert!(sender.enable_studio(0).is_err());
    assert!(sender.enable_studio(250_001).is_err());
    // At MTU 1390, the nine strips need 168 or 184 DATA packets plus
    // 25 full G8 parity packets. Each adds 24 + 16 + 8 + 20 bytes.
    for (id, budget, packets, wire_bytes) in
        [(0, 225_000, 193, 272_874), (1, 250_000, 209, 298_962)]
    {
        let before = sender.stats().wire_payload_bytes;
        sender.enable_studio(budget).unwrap();
        let floor = if id == 0 { 131 } else { 144 };
        let previous = sender.active_pacing_mbps();
        assert!(sender.set_pacing_mbps(floor - 1).is_err());
        assert_eq!(sender.active_pacing_mbps(), previous);
        sender.set_pacing_mbps(150).unwrap();
        let report = sender.send_frame(&VideoFrame::synthetic_1080p(id)).unwrap();
        assert_eq!(report.coded_bytes, budget);
        assert_eq!(report.packets_sent, packets);
        assert_eq!(
            sender.stats().wire_payload_bytes - before + 28 * packets,
            wire_bytes
        );
    }
    handle.join().unwrap();
}

#[test]
fn negotiated_audio_follows_video_timestamp_wrap() {
    use prism_sdk::AudioCodec;
    let (tx, tx_pub, rx, rx_pub) = identities();
    let codec = CodecKind::Lossless;
    let bound = Receiver::bind_with_audio(StreamConfig::default_1080p60(
        loopback(0),
        rx,
        tx_pub,
        codec,
    ))
    .unwrap();
    let mut cfg = StreamConfig::default_1080p60(loopback(0), tx, rx_pub, codec);
    cfg.peer_addr = Some(loopback(bound.local_port().unwrap()));
    let handle = thread::spawn(move || {
        let mut receiver = bound.accept().unwrap();
        let picture = receiver.recv_frame(5000).unwrap().unwrap();
        assert_eq!(
            receiver.pop_audio_for(u32::MAX - 1499, 0).unwrap().data,
            [7; 3000]
        );
        assert!(receiver.pop_audio_for(u32::MAX - 1000, 90).is_none());
        let sound = receiver.pop_audio_for(picture.pts_90khz, 90).unwrap();
        assert_eq!(sound.pts_90khz, 20);
        assert_eq!(sound.data, vec![0; 1920]);
        assert!(receiver.pop_audio_for(20, 90).is_none());
    });
    let mut sender = Sender::connect_with_audio(cfg).unwrap();
    sender
        .send_audio(AudioCodec::Lpcm16, 20, &[0; 1920])
        .unwrap();
    sender
        .send_audio(AudioCodec::Lpcm16, u32::MAX - 1499, &[7; 3000])
        .unwrap();
    sender.send_frame(&VideoFrame::synthetic_1080p(0)).unwrap();
    handle.join().unwrap();
}
