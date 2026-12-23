//! UDP end-to-end integration test.
//!
//! Runs the full lifecycle over real loopback UDP: P3 handshake with a cookie
//! retry, P2.1 strip transmission with one dropped fragment repaired by XOR,
//! unrecoverable loss producing a stale-IDR feedback, epoch advance and a
//! clean CLOSE.

use std::sync::{Arc, Mutex};

use prism::codec::geometry;
use prism::crypto::KeyPair;
use prism::media::{receiver as media_rx, sender as media_tx, wire};
use prism::random::RandomSource as _;
use prism::types::Result;
use prism::{admission, control, negotiation, protocol, session};
use prism_platform::random::FakeRandom;
use prism_platform::{clock, udp};

struct EmitCtx<'a> {
    sock: &'a udp::Socket,
    dst: udp::Address,
    pkt_idx: usize,
    drop_at_a: Option<usize>,
    drop_at_b: Option<usize>,
}

impl EmitCtx<'_> {
    fn emit(&mut self, pkt: &[u8]) -> Result<()> {
        let idx = self.pkt_idx;
        self.pkt_idx += 1;
        if Some(idx) == self.drop_at_a || Some(idx) == self.drop_at_b {
            return Ok(());
        }
        self.sock.send(self.dst, pkt)?;
        Ok(())
    }
}

struct RxCtx {
    completed: usize,
    repaired: usize,
    last_frame: u32,
    last_data: [u8; 4096],
    last_size: usize,
}

impl RxCtx {
    fn on_strip(&mut self, ev: &media_rx::StripEvent<'_>) {
        self.completed += 1;
        if ev.repaired {
            self.repaired += 1;
        }
        self.last_frame = ev.frame_id;
        let sz = usize::try_from(ev.size).unwrap();
        if sz <= self.last_data.len() {
            self.last_data[..sz].copy_from_slice(&ev.data[..sz]);
            self.last_size = sz;
        }
    }
}

fn recv_datagram(
    sock: &udp::Socket,
    buf: &mut [u8],
    timeout_ms: u32,
) -> Option<(usize, udp::Address)> {
    match sock.receive_timeout(buf, Some(timeout_ms)).unwrap() {
        udp::RecvOutcome::Datagram { len, from } => Some((len, from)),
        udp::RecvOutcome::Timeout => None,
        other => panic!("unexpected UDP receive outcome: {other:?}"),
    }
}

#[test]
fn udp_e2e_full_lifecycle() {
    let tx_sock =
        udp::Socket::open(Some("127.0.0.1"), 0, false, udp::DEFAULT_RCVBUF_BYTES).unwrap();
    let rx_sock =
        udp::Socket::open(Some("127.0.0.1"), 0, false, udp::DEFAULT_RCVBUF_BYTES).unwrap();
    let rx_addr = udp::Address::parse_ipv4("127.0.0.1", rx_sock.local_port().unwrap()).unwrap();

    let mut seed_rng = FakeRandom::new(0x5151_5152);
    let (mut tx_seed, mut rx_seed) = ([0u8; 32], [0u8; 32]);
    seed_rng.fill(&mut tx_seed).unwrap();
    seed_rng.fill(&mut rx_seed).unwrap();
    let tx_kp = KeyPair::from_secret(tx_seed);
    let rx_kp = KeyPair::from_secret(rx_seed);
    let (tx_pub, rx_pub) = (tx_kp.public, rx_kp.public);
    let mut psk = [0u8; 32];
    seed_rng.fill(&mut psk).unwrap();

    let params = negotiation::Params {
        version: protocol::P3_VERSION,
        role: protocol::Role::Source,
        codec_profiles: 1u16 << (protocol::CodecProfile::Raw as u8),
        width: 1920,
        height: 1080,
        fps_num: 60,
        fps_den: 1,
        pixfmt: protocol::PixelFormat::I422,
        strip_count: 9,
        geometry_id: protocol::GeometryId::EvenRowBoundaries,
        mtu_width: 1390,
        pacing_open_mbps: 350,
        pacing_steady_mbps: 250,
        flags: protocol::neg_flag::REQUIRE_AUTH
            | protocol::neg_flag::ENCRYPT
            | protocol::neg_flag::PSK_USED,
        capabilities: protocol::capability::FEEDBACK_EXT | protocol::capability::COOKIE_SUPPORTED,
    };
    let resp_params = negotiation::Params {
        role: protocol::Role::Sink,
        ..params
    };

    let mut rng = FakeRandom::new(0x1234_5678);
    let mut init_s = session::Session::new(&session::Config {
        is_initiator: true,
        suite: protocol::CipherSuite::IkPsk2ChaChaPoly,
        local_static: tx_kp,
        peer_static: rx_pub,
        psk: Some(psk),
        local_params: params,
        ..session::Config::default()
    })
    .unwrap();
    let mut resp_s = session::Session::new(&session::Config {
        is_initiator: false,
        suite: protocol::CipherSuite::IkPsk2ChaChaPoly,
        local_static: rx_kp,
        peer_static: tx_pub,
        psk: Some(psk),
        local_params: resp_params,
        require_cookie: true,
        ..session::Config::default()
    })
    .unwrap();
    let now = clock::monotonic_ns();
    let adm = Arc::new(Mutex::new(
        admission::Admission::new(&mut rng, now).unwrap(),
    ));

    let mut pkt = [0u8; 2048];
    let mut reply = [0u8; 2048];

    let mut len = init_s.start(&mut rng, now, &mut pkt).unwrap();
    tx_sock.send(rx_addr, &pkt[..len]).unwrap();

    let (mlen, from) = recv_datagram(&rx_sock, &mut pkt, 500).unwrap();
    let mut peer = from.peer();
    let session::HelloInitOutcome::Retry(retry_len) = resp_s
        .on_hello_init(&mut rng, &pkt[..mlen], &peer, &adm, now, &mut reply)
        .unwrap()
    else {
        panic!("expected HELLO_RETRY");
    };
    assert_eq!(protocol::HsType::HelloRetry as u8, reply[4]);
    rx_sock.send(from, &reply[..retry_len]).unwrap();

    let (mlen, _) = recv_datagram(&tx_sock, &mut pkt, 500).unwrap();
    len = init_s
        .on_hello_retry(&pkt[..mlen], now, &mut reply)
        .unwrap();
    tx_sock.send(rx_addr, &reply[..len]).unwrap();

    let (mlen, from) = recv_datagram(&rx_sock, &mut pkt, 500).unwrap();
    peer = from.peer();
    let session::HelloInitOutcome::Resp(len) = resp_s
        .on_hello_init(&mut rng, &pkt[..mlen], &peer, &adm, now, &mut reply)
        .unwrap()
    else {
        panic!("expected HELLO_RESP");
    };
    rx_sock.send(from, &reply[..len]).unwrap();

    let (mlen, _) = recv_datagram(&tx_sock, &mut pkt, 500).unwrap();
    let len = init_s.on_hello_resp(&pkt[..mlen], now, &mut reply).unwrap();
    tx_sock.send(rx_addr, &reply[..len]).unwrap();

    let (mlen, _) = recv_datagram(&rx_sock, &mut pkt, 500).unwrap();
    control::on_control(&mut resp_s, &pkt[..mlen], now, Some(&mut reply)).unwrap();
    assert_eq!(session::State::Established, resp_s.state());
    assert_eq!(session::State::Established, init_s.state());

    let tx_sid = init_s.media().unwrap().session_id();
    let rx_sid = resp_s.media().unwrap().session_id();
    assert_eq!(tx_sid, rx_sid);

    let mut rctx = RxCtx {
        completed: 0,
        repaired: 0,
        last_frame: 0,
        last_data: [0u8; 4096],
        last_size: 0,
    };
    let mut p2rx = media_rx::Receiver::new(&media_rx::Config {
        session_id: rx_sid,
        profile: protocol::CodecProfile::Raw as u8,
        strip_count: 9,
        mtu_width: 1390,
        max_strip_size: 4096,
        require_auth: true,
        support_feedback_ext: true,
        enable_burst_fec: false,
    })
    .unwrap();

    let mut payload = [0u8; 3500];
    for (i, p) in payload.iter_mut().enumerate() {
        *p = u8::try_from(i % 256)
            .unwrap()
            .wrapping_mul(17)
            .wrapping_add(3);
    }

    let txcfg = media_tx::Config {
        session_id: tx_sid,
        profile: protocol::CodecProfile::Raw as u8,
        strip_count: 9,
        mtu_width: 1390,
        flags: protocol::flags::AUTH | protocol::flags::ENCRYPTED,
        use_lpt: false,
    };
    let strip = media_tx::Strip {
        strip_id: 0,
        data: &payload,
        is_idr: true,
        est_decode_us: 0,
    };
    let mut ectx = EmitCtx {
        sock: &tx_sock,
        dst: rx_addr,
        pkt_idx: 0,
        drop_at_a: Some(1),
        drop_at_b: None,
    };
    media_tx::send_strip(
        &txcfg,
        Some(init_s.media().unwrap()),
        0,
        0,
        &strip,
        true,
        &mut |p| ectx.emit(p),
    )
    .unwrap();

    while let Some((mlen, _)) = recv_datagram(&rx_sock, &mut pkt, 50) {
        let ks = resp_s.media().unwrap();
        p2rx.ingest(
            &pkt[..mlen],
            Some(ks),
            now,
            Some(&mut |ev| rctx.on_strip(ev)),
        )
        .unwrap();
    }
    assert_eq!(1, rctx.completed);
    assert_eq!(1, rctx.repaired);
    assert_eq!(0, rctx.last_frame);
    assert_eq!(payload.len(), rctx.last_size);
    assert_eq!(&payload[..], &rctx.last_data[..rctx.last_size]);

    ectx.pkt_idx = 0;
    ectx.drop_at_a = Some(0);
    ectx.drop_at_b = Some(1);
    media_tx::send_strip(
        &txcfg,
        Some(init_s.media().unwrap()),
        1,
        1500,
        &strip,
        true,
        &mut |p| ectx.emit(p),
    )
    .unwrap();
    while let Some((mlen, _)) = recv_datagram(&rx_sock, &mut pkt, 50) {
        let ks = resp_s.media().unwrap();
        p2rx.ingest(
            &pkt[..mlen],
            Some(ks),
            now,
            Some(&mut |ev| rctx.on_strip(ev)),
        )
        .unwrap();
    }
    p2rx.expire(2);
    let fb = p2rx.feedback(1);
    assert_ne!(0, fb.stale_idr_mask & 1);

    let flags = protocol::flags::AUTH | protocol::flags::ENCRYPTED;
    let len = wire::encode_feedback(&fb, 1, flags, 1390, Some(resp_s.media().unwrap()), &mut pkt)
        .unwrap();
    let (dfb, fb_seq) =
        wire::decode_feedback(&pkt[..len], Some(&*init_s.media().unwrap()), now, true).unwrap();
    assert_eq!(1, fb_seq);
    assert_ne!(0, dfb.stale_idr_mask & 1);
    assert!(geometry::should_code_idr(
        2,
        0,
        geometry::DEFAULT_REFRESH_K,
        dfb.stale_idr_mask
    ));

    let len = control::rotate_epoch(&mut init_s, now, &mut pkt).unwrap();
    tx_sock.send(rx_addr, &pkt[..len]).unwrap();
    let (mlen, _) = recv_datagram(&rx_sock, &mut pkt, 200).unwrap();
    control::on_control(&mut resp_s, &pkt[..mlen], now, Some(&mut reply)).unwrap();
    assert_eq!(1, resp_s.media().unwrap().current_epoch());

    // Leave the responder's new handshake pending while old media arrives.
    let now = now + 1_000_000_000;
    let len = init_s.start_rekey(&mut rng, now, &mut pkt).unwrap();
    tx_sock.send(rx_addr, &pkt[..len]).unwrap();
    let (mlen, from) = recv_datagram(&rx_sock, &mut pkt, 500).unwrap();
    let session::HelloInitOutcome::Retry(len) = resp_s
        .on_hello_init(&mut rng, &pkt[..mlen], &from.peer(), &adm, now, &mut reply)
        .unwrap()
    else {
        panic!("expected rekey HELLO_RETRY");
    };
    rx_sock.send(from, &reply[..len]).unwrap();
    let (mlen, _) = recv_datagram(&tx_sock, &mut pkt, 500).unwrap();
    let len = init_s
        .on_hello_retry(&pkt[..mlen], now, &mut reply)
        .unwrap();
    tx_sock.send(rx_addr, &reply[..len]).unwrap();
    let (mlen, from) = recv_datagram(&rx_sock, &mut pkt, 500).unwrap();
    let session::HelloInitOutcome::Resp(len) = resp_s
        .on_hello_init(&mut rng, &pkt[..mlen], &from.peer(), &adm, now, &mut reply)
        .unwrap()
    else {
        panic!("expected rekey HELLO_RESP");
    };
    rx_sock.send(from, &reply[..len]).unwrap();
    assert_eq!(rx_sid, resp_s.media().unwrap().session_id());

    let short = media_tx::Strip {
        data: b"media across rekey",
        ..strip
    };
    for frame in [2, 3] {
        if frame == 3 {
            let (mlen, _) = recv_datagram(&tx_sock, &mut pkt, 500).unwrap();
            let len = init_s.on_hello_resp(&pkt[..mlen], now, &mut reply).unwrap();
            tx_sock.send(rx_addr, &reply[..len]).unwrap();
            let (mlen, _) = recv_datagram(&rx_sock, &mut pkt, 500).unwrap();
            control::on_control(&mut resp_s, &pkt[..mlen], now, Some(&mut reply)).unwrap();
            let new_sid = resp_s.media().unwrap().session_id();
            assert_ne!(rx_sid, new_sid);
            assert_eq!(new_sid, init_s.media().unwrap().session_id());
            p2rx = media_rx::Receiver::new(&media_rx::Config {
                session_id: new_sid,
                ..*p2rx.cfg()
            })
            .unwrap();
        }
        let keys = init_s.media().unwrap();
        let cfg = media_tx::Config {
            session_id: keys.session_id(),
            ..txcfg
        };
        ectx.pkt_idx = 0;
        ectx.drop_at_a = Some(1);
        ectx.drop_at_b = None;
        let pts = frame * 1500;
        media_tx::send_strip(&cfg, Some(keys), frame, pts, &short, true, &mut |p| {
            ectx.emit(p)
        })
        .unwrap();
        let (mlen, _) = recv_datagram(&rx_sock, &mut pkt, 500).unwrap();
        p2rx.ingest(
            &pkt[..mlen],
            Some(resp_s.media().unwrap()),
            now,
            Some(&mut |event| {
                assert_eq!(pts, event.pts_90khz);
                rctx.on_strip(event);
            }),
        )
        .unwrap();
        assert_eq!(frame as usize, rctx.completed);
        assert_eq!(frame, rctx.last_frame);
        assert_eq!(short.data, &rctx.last_data[..rctx.last_size]);
    }

    let len = init_s.close(0, now, Some(&mut pkt)).unwrap();
    tx_sock.send(rx_addr, &pkt[..len]).unwrap();
    let (mlen, _) = recv_datagram(&rx_sock, &mut pkt, 200).unwrap();
    control::on_control(&mut resp_s, &pkt[..mlen], now, Some(&mut reply)).unwrap();
    assert_eq!(session::State::Idle, resp_s.state());
}
