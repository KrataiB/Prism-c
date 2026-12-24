//! HELLO framing and the post-handshake control plane (specification 8.5,
//! 8.9, 8.10): control message emission and dispatch, media-based session
//! confirmation and epoch rotation.

use prism_core::bytes::{read_be16, write_be16};
use prism_core::protocol;
use prism_core::{Error, Status};
use prism_media::media::keys::{self, MediaContext};
use prism_media::media::wire as media;

use crate::session::{Session, State, tx_dir, tx_flags};

/// Decoded P3 HELLO datagram: the 4-byte sub-header plus a body borrowing the
/// packet.
#[derive(Debug, PartialEq, Eq)]
pub struct Hello<'a> {
    pub hs_type: u8,
    pub hs_flags: u8,
    pub body: &'a [u8],
}

/// Encodes a HELLO datagram (8.5): 4-byte P2.1 common header with `msg_type`
/// HELLO, no AUTH, then `hs_type | hs_flags | be16(body_len) | body`.
///
/// # Errors
/// [`Status::Invalid`] when the datagram exceeds the 8.5 bound,
/// [`Status::BufferTooSmall`] when `out` cannot hold it.
pub fn hello_encode(
    hs_type: u8,
    hs_flags: u8,
    body: &[u8],
    out: &mut [u8],
) -> Result<usize, Status> {
    let total = protocol::P2_COMMON_SIZE
        .checked_add(protocol::HS_SUBHEADER_SIZE)
        .and_then(|n| n.checked_add(body.len()))
        .ok_or(Status::Invalid)?;
    if total > protocol::HS_MAX_UDP_PAYLOAD {
        return Err(Status::Invalid);
    }
    if out.len() < total {
        return Err(Status::BufferTooSmall);
    }
    let body_len = u16::try_from(body.len()).expect("bounded by HS_MAX_UDP_PAYLOAD");
    out[0] = protocol::P2_MAGIC[0];
    out[1] = protocol::P2_MAGIC[1];
    out[2] = protocol::MsgType::HELLO.0 << 4;
    out[3] = 0;
    out[4] = hs_type;
    out[5] = hs_flags & protocol::HS_FLAG_COOKIE_PRESENT;
    write_be16((&mut out[6..8]).try_into().unwrap(), body_len);
    out[8..][..body.len()].copy_from_slice(body);
    Ok(total)
}

/// Decodes and validates a HELLO datagram. Reserved `hs_flags` bits are ignored
/// on receive (8.5). `body` borrows `pkt`.
///
/// # Errors
/// [`Status::Invalid`] for a short, oversized or malformed datagram.
pub fn hello_decode(pkt: &[u8]) -> Result<Hello<'_>, Status> {
    if pkt.len() < 8 || pkt.len() > protocol::HS_MAX_UDP_PAYLOAD {
        return Err(Status::Invalid);
    }
    if pkt[0] != protocol::P2_MAGIC[0] || pkt[1] != protocol::P2_MAGIC[1] {
        return Err(Status::Invalid);
    }
    if pkt[2] != (protocol::MsgType::HELLO.0 << 4) || pkt[3] != 0 {
        return Err(Status::Invalid);
    }
    let body_len = read_be16(&[pkt[6], pkt[7]]);
    if 8 + usize::from(body_len) != pkt.len() {
        return Err(Status::Invalid);
    }
    Ok(Hello {
        hs_type: pkt[4],
        hs_flags: pkt[5] & protocol::HS_FLAG_COOKIE_PRESENT,
        body: &pkt[8..],
    })
}

/// Encodes a CONTROL message under the current session key and advances the
/// control sequence.
///
/// # Errors
/// Propagates [`media::encode_control`] errors as [`Error`].
pub fn emit_control(
    s: &mut Session,
    ctrl_type: u8,
    body: &[u8],
    now_ns: u64,
    out: &mut [u8],
) -> Result<usize, Error> {
    let out_len = media::encode_control(
        ctrl_type,
        0,
        body,
        s.ctrl_seq_tx,
        s.agreed.mtu_width,
        tx_flags(s),
        tx_dir(s),
        Some(&mut s.media_keys),
        out,
    )?;
    s.ctrl_seq_tx = s.ctrl_seq_tx.wrapping_add(1);
    s.last_tx_ns = now_ns;
    Ok(out_len)
}

/// Encodes one MTU probe datagram for `probe_id`/`width` and records it as
/// the outstanding probe. The body is `u16 width | u16 probe_id` zero-padded
/// to `width - 4` bytes, so the resulting UDP payload size equals a media
/// datagram of the tested width (CONTROL overhead 44 vs media overhead 40).
///
/// # Errors
/// [`Status::Invalid`] for widths whose padded body cannot hold the header,
/// plus [`emit_control`] errors.
pub(crate) fn encode_mtu_probe(
    s: &mut Session,
    probe_id: u16,
    width: u16,
    now_ns: u64,
    out: &mut [u8],
) -> Result<usize, Error> {
    let body_len = usize::from(width).saturating_sub(4);
    if body_len < 4 {
        return Err(Status::Invalid.into());
    }
    let mut body = [0u8; protocol::P2_MAX_MTU_WIDTH as usize];
    write_be16((&mut body[0..2]).try_into().unwrap(), width);
    write_be16((&mut body[2..4]).try_into().unwrap(), probe_id);
    let len = emit_control(
        s,
        protocol::CtrlType::MtuProbe as u8,
        &body[..body_len],
        now_ns,
        out,
    )?;
    s.mtu_probe_pending = Some((probe_id, width, now_ns));
    Ok(len)
}

/// Starts a correlated MTU probe for `width`: allocates the next probe id,
/// sends the padded probe, and marks it outstanding for `tick` retransmits
/// and `MTU_PROBE_ACK` confirmation. At most one probe is outstanding at a
/// time; callers drive any search strategy (for example binary search)
/// sequentially on top of [`Session::confirmed_mtu_width`].
///
/// # Errors
/// [`Status::State`] when the session has no media keys or a probe is
/// already outstanding, [`Status::Invalid`] when `width` is outside
/// `P2_MIN_MTU_WIDTH..=agreed.mtu_width`, plus encoding errors.
pub fn emit_mtu_probe(
    s: &mut Session,
    width: u16,
    now_ns: u64,
    out: &mut [u8],
) -> Result<usize, Error> {
    if s.closed || !s.has_media_keys {
        return Err(Status::State.into());
    }
    if !s.valid_time(now_ns) || width < protocol::P2_MIN_MTU_WIDTH || width > s.agreed.mtu_width {
        return Err(Status::Invalid.into());
    }
    if s.mtu_probe_pending.is_some() {
        return Err(Status::State.into());
    }
    s.mtu_next_probe_id = s.mtu_next_probe_id.wrapping_add(1);
    if s.mtu_next_probe_id == 0 {
        s.mtu_next_probe_id = 1;
    }
    s.mtu_probe_retries = 0;
    encode_mtu_probe(s, s.mtu_next_probe_id, width, now_ns, out)
}

/// Swaps pending rekey keys and parameters into place once the peer proves
/// possession of them, and promotes CONFIRMING to ESTABLISHED.
fn confirm_media(s: &mut Session, pending: bool, now_ns: u64) {
    if pending {
        s.media_keys = core::mem::take(&mut s.pending_keys);
        s.agreed = s.pending_agreed;
        s.has_pending_keys = false;
        s.rekey_request_sent = false;
        s.ctrl_seq_tx = 0;
    }
    if pending || s.state == State::Confirming {
        s.state = State::Established;
        s.state_enter_ns = now_ns;
    }
    s.last_rx_ns = now_ns;
}

/// Verifies a media/feedback datagram as session confirmation when
/// `HELLO_CONFIRM` was lost. The payload is not dispatched.
///
/// # Errors
/// [`Status::State`], [`Status::Invalid`], plus [`media::open_packet`] errors.
pub fn on_media(s: &mut Session, pkt: &[u8], now_ns: u64) -> Result<(), Error> {
    if s.closed || !s.has_media_keys {
        return Err(Status::State.into());
    }
    if !s.valid_time(now_ns) {
        return Err(Status::Invalid.into());
    }

    let hdr = media::header_decode(pkt)?;
    let dir = if hdr.msg_type == protocol::MsgType::DATA.0
        || hdr.msg_type == protocol::MsgType::PARITY.0
        || hdr.msg_type == protocol::MsgType::BURST_PARITY.0
        || hdr.msg_type == protocol::MsgType::AUDIO.0
    {
        0
    } else if hdr.msg_type == protocol::MsgType::FEEDBACK.0
        || hdr.msg_type == protocol::MsgType::FEEDBACK_EXT.0
    {
        1
    } else {
        return Err(Status::Invalid.into());
    };

    let mut payload = [0u8; protocol::P2_MAX_MTU_WIDTH as usize];

    let pending = s.has_pending_keys
        && media::open_packet(pkt, Some(&s.pending_keys), dir, now_ns, true, &mut payload).is_ok();
    if !pending {
        let _ = media::open_packet(pkt, Some(&s.media_keys), dir, now_ns, true, &mut payload)?;
    }
    confirm_media(s, pending, now_ns);
    Ok(())
}

/// Handles an incoming CONTROL datagram (including `HELLO_CONFIRM`, `KEEPALIVE`,
/// `MTU_PROBE`, `EPOCH_ADVANCE`, `REKEY_REQUEST` and `CLOSE`).
///
/// # Errors
/// [`Status::State`], [`Status::Invalid`], [`Status::Unsupported`] for STATS,
/// plus AEAD verification errors.
pub fn on_control(
    s: &mut Session,
    pkt: &[u8],
    now_ns: u64,
    out_reply: Option<&mut [u8]>,
) -> Result<usize, Error> {
    on_control_event(s, pkt, now_ns, out_reply, |_, _, _| {})
}

/// Process a control once, lending authenticated live control bodies to the callback.
/// The callback receives the type, sequence and body for this call only.
///
/// # Errors
/// Same errors as [`on_control`].
pub fn on_control_event(
    s: &mut Session,
    pkt: &[u8],
    now_ns: u64,
    out_reply: Option<&mut [u8]>,
    event: impl FnOnce(protocol::CtrlType, u32, &[u8]),
) -> Result<usize, Error> {
    if s.closed || !s.has_media_keys {
        return Err(Status::State.into());
    }
    if !s.valid_time(now_ns) {
        return Err(Status::Invalid.into());
    }

    let expected_dir = u8::from(s.is_initiator);
    // Allow full MTU-sized control bodies (e.g. padded MTU_PROBE per spec 8.9).
    let mut body = [0u8; protocol::P2_MAX_MTU_WIDTH as usize];

    let (used_pending, ctype, seq, body_len, first_byte) = if s.has_pending_keys
        && let Ok(ctrl) = media::decode_control(
            pkt,
            Some(&s.pending_keys),
            expected_dir,
            now_ns,
            true,
            &mut body,
        ) {
        (
            true,
            ctrl.control_type,
            ctrl.control_seq,
            ctrl.body.len(),
            ctrl.body.first().copied().unwrap_or(0),
        )
    } else {
        let ctrl = media::decode_control(
            pkt,
            Some(&s.media_keys),
            expected_dir,
            now_ns,
            true,
            &mut body,
        )?;
        (
            false,
            ctrl.control_type,
            ctrl.control_seq,
            ctrl.body.len(),
            ctrl.body.first().copied().unwrap_or(0),
        )
    };

    let one_byte_body = ctype == protocol::CtrlType::EpochAdvance as u8
        || ctype == protocol::CtrlType::RekeyRequest as u8
        || ctype == protocol::CtrlType::Close as u8;
    if (ctype == protocol::CtrlType::Keepalive as u8 && body_len != 0)
        || (one_byte_body && body_len != 1)
        || (ctype == protocol::CtrlType::Stats as u8 && body_len != 12)
        || (ctype == protocol::CtrlType::MtuProbe as u8 && body_len < 2)
        || (ctype == protocol::CtrlType::MtuProbeAck as u8 && body_len != 4)
    {
        return Err(Status::Invalid.into());
    }

    confirm_media(s, used_pending, now_ns);

    let flags = tx_flags(s);
    let dir = tx_dir(s);

    match protocol::CtrlType::from_u8(ctype) {
        Some(t @ (protocol::CtrlType::Metadata | protocol::CtrlType::Tally)) => {
            if s.agreed.capabilities & protocol::capability::LIVE_V1 != 0 {
                event(t, seq, &body[..body_len]);
            }
            Ok(0)
        }
        Some(protocol::CtrlType::Keepalive) | None => Ok(0),
        Some(protocol::CtrlType::MtuProbe) => {
            if let Some(buf) = out_reply {
                // Body: `u16 width | u16 probe_id | padding`. Legacy probes
                // carrying only the width answer with probe_id 0 so an
                // updated prober can still correlate (its ids start at 1).
                let probed_width: [u8; 2] = body[0..2].try_into().unwrap();
                let probe_id: [u8; 2] = if body_len >= 4 {
                    body[2..4].try_into().unwrap()
                } else {
                    [0, 0]
                };
                let mut ack = [0u8; 4];
                ack[0..2].copy_from_slice(&probe_id);
                ack[2..4].copy_from_slice(&probed_width);
                let seq = s.ctrl_seq_tx;
                s.ctrl_seq_tx = s.ctrl_seq_tx.wrapping_add(1);
                s.last_tx_ns = now_ns;
                return media::encode_control(
                    protocol::CtrlType::MtuProbeAck as u8,
                    0,
                    &ack,
                    seq,
                    s.agreed.mtu_width,
                    flags,
                    dir,
                    Some(&mut s.media_keys),
                    buf,
                );
            }
            Ok(0)
        }
        Some(protocol::CtrlType::MtuProbeAck) => {
            // Only an ack echoing the outstanding probe confirms a width:
            // delayed keepalives or stale acks confirm nothing.
            let ack_id: [u8; 2] = body[0..2].try_into().unwrap();
            let ack_width: [u8; 2] = body[2..4].try_into().unwrap();
            let (ack_id, ack_width) = (read_be16(&ack_id), read_be16(&ack_width));
            if let Some((pending_id, pending_width, _)) = s.mtu_probe_pending
                && pending_id == ack_id
                && pending_width == ack_width
            {
                s.mtu_confirmed_width = ack_width;
                s.mtu_probe_pending = None;
                s.mtu_probe_retries = 0;
            }
            Ok(0)
        }
        Some(protocol::CtrlType::EpochAdvance) => {
            let next_epoch = first_byte & 0x0F;
            if next_epoch == (s.media_keys.current_epoch().wrapping_add(1) & 0x0F) {
                s.media_keys.rotate(now_ns)?;
            }
            Ok(0)
        }
        Some(protocol::CtrlType::RekeyRequest) => {
            s.rekey_requested = true;
            Ok(0)
        }
        Some(protocol::CtrlType::Close) => {
            s.close_received = true;
            let result = if !s.close_sent
                && let Some(buf) = out_reply
            {
                let reason_buf = [first_byte];
                let seq = s.ctrl_seq_tx;
                s.ctrl_seq_tx = s.ctrl_seq_tx.wrapping_add(1);
                s.close_sent = true;
                media::encode_control(
                    protocol::CtrlType::Close as u8,
                    0,
                    &reason_buf,
                    seq,
                    s.agreed.mtu_width,
                    flags,
                    dir,
                    Some(&mut s.media_keys),
                    buf,
                )
            } else {
                Ok(0)
            };
            s.zeroize();
            result
        }
        Some(protocol::CtrlType::Stats) => Err(Status::Unsupported.into()),
    }
}

/// Announces the next epoch to the peer using the current epoch key, then
/// rotates only if the announcement was encoded.
///
/// # Errors
/// [`Status::State`], [`Status::Invalid`], plus rotation and encoding errors.
pub fn rotate_epoch(s: &mut Session, now_ns: u64, out_pkt: &mut [u8]) -> Result<usize, Error> {
    if !s.media_ready() {
        return Err(Status::State.into());
    }
    if !s.valid_time(now_ns)
        || now_ns < s.media_keys.epoch_start_ns()
        || now_ns > u64::MAX - s.media_keys.grace_ns()
    {
        return Err(Status::Invalid.into());
    }
    let mut next = s.media_keys.clone();
    next.rotate(now_ns)?;

    let epoch_byte = [next.current_epoch()];
    let out_len = media::encode_control(
        protocol::CtrlType::EpochAdvance as u8,
        0,
        &epoch_byte,
        s.ctrl_seq_tx,
        s.agreed.mtu_width,
        tx_flags(s),
        tx_dir(s),
        Some(&mut s.media_keys),
        out_pkt,
    )?;

    next.set_session_pkt_count(s.media_keys.session_pkt_count());
    if s.media_keys.rehandshake_required() {
        next.mark_rehandshake_required();
    }
    s.media_keys = next;
    s.ctrl_seq_tx = s.ctrl_seq_tx.wrapping_add(1);
    s.last_tx_ns = now_ns;
    Ok(out_len)
}

/// Media context helper used by tests and callers that only need a snapshot.
///
/// # Errors
/// [`Status::State`] when the schedule is closed.
pub fn media_info(ks: &MediaContext) -> Result<keys::Info, Error> {
    ks.info()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hello_encode_and_decode_round_trip() {
        let mut body = [0u8; 40];
        for (i, b) in body.iter_mut().enumerate() {
            *b = i as u8;
        }
        let mut pkt = [0u8; protocol::HS_MAX_UDP_PAYLOAD];
        let len = hello_encode(protocol::HsType::HelloInit as u8, 0xFF, &body, &mut pkt).unwrap();
        assert_eq!(8 + 40, len);
        assert_eq!(protocol::P2_MAGIC[0], pkt[0]);
        assert_eq!(0x50, pkt[2]);
        assert_eq!(0, pkt[3]);
        assert_eq!(protocol::HS_FLAG_COOKIE_PRESENT, pkt[5]);

        let hello = hello_decode(&pkt[..len]).unwrap();
        assert_eq!(protocol::HsType::HelloInit as u8, hello.hs_type);
        assert_eq!(protocol::HS_FLAG_COOKIE_PRESENT, hello.hs_flags);
        assert_eq!(&body, hello.body);
    }

    #[test]
    fn hello_decode_rejects_malformed_datagrams() {
        let mut pkt = [0u8; 16];
        hello_encode(protocol::HsType::HelloRetry as u8, 0, &[], &mut pkt).unwrap();
        assert_eq!(Err(Status::Invalid), hello_decode(&pkt[..7]));
        let mut bad = pkt;
        bad[0] = b'X';
        assert_eq!(Err(Status::Invalid), hello_decode(&bad));
        bad = pkt;
        bad[2] = protocol::MsgType::CONTROL.0 << 4;
        assert_eq!(Err(Status::Invalid), hello_decode(&bad));
        assert_eq!(Err(Status::Invalid), hello_decode(&pkt[..9]));
    }

    #[test]
    fn hello_encode_enforces_the_datagram_bound_and_capacity() {
        let big = [0u8; protocol::HS_MAX_UDP_PAYLOAD];
        let mut out = [0u8; protocol::HS_MAX_UDP_PAYLOAD];
        assert_eq!(Err(Status::Invalid), hello_encode(1, 0, &big, &mut out));
        assert_eq!(
            Err(Status::BufferTooSmall),
            hello_encode(1, 0, b"abc", &mut out[..8])
        );
        assert_eq!(11, hello_encode(1, 0, b"abc", &mut out).unwrap());
    }

    #[test]
    fn rotate_epoch_announces_the_next_epoch_and_advances_the_schedule() {
        use crate::negotiation::Params;
        use crate::noise;
        use crate::session::Config;

        let a = noise::test_keypair_increment(0x10);
        let b = noise::test_keypair_increment(0x30);
        let cfg = Config {
            is_initiator: true,
            local_static: a,
            peer_static: b.public,
            local_params: Params {
                version: protocol::P3_VERSION,
                codec_profiles: 1,
                width: 1920,
                height: 1080,
                fps_num: 60,
                fps_den: 1,
                strip_count: 1,
                mtu_width: protocol::P2_DEFAULT_MTU_WIDTH,
                ..Default::default()
            },
            ..Config::default()
        };
        let mut s = Session::new(&cfg).unwrap();
        let mut pkt = [0u8; 512];
        assert_eq!(
            Err(Status::State.into()),
            rotate_epoch(&mut s, 1_000, &mut pkt)
        );

        let master = [0x11u8; 32];
        let salt = [0x22u8; 32];
        s.media_keys = MediaContext::new(
            &master,
            &salt,
            7,
            prism_crypto::AeadAlg::Aes128Gcm,
            0,
            1_000,
        )
        .unwrap();
        s.has_media_keys = true;
        s.state = State::Established;
        s.state_enter_ns = 1_000;
        s.last_rx_ns = 1_000;
        s.last_tx_ns = 1_000;
        s.last_retransmit_ns = 1_000;
        s.last_tick_ns = 1_000;
        s.agreed.mtu_width = protocol::P2_DEFAULT_MTU_WIDTH;

        let len = rotate_epoch(&mut s, 2_000, &mut pkt).unwrap();
        assert!(len > 0);
        assert_eq!(1, s.media_keys.current_epoch());
        let mut body = [0u8; 1];
        let ctrl =
            media::decode_control(&pkt[..len], Some(&s.media_keys), 0, 2_000, true, &mut body)
                .unwrap();
        assert_eq!(protocol::CtrlType::EpochAdvance as u8, ctrl.control_type);
        assert_eq!(&[1], ctrl.body);

        assert_eq!(
            Err(Status::Invalid.into()),
            rotate_epoch(&mut s, 1_500, &mut pkt)
        );
    }

    #[test]
    fn mtu_probe_larger_than_256_bytes_is_accepted() {
        use crate::negotiation::Params;
        use crate::noise;
        use crate::session::Config;

        let a = noise::test_keypair_increment(0x10);
        let b = noise::test_keypair_increment(0x30);
        let cfg = Config {
            is_initiator: false,
            local_static: b,
            peer_static: a.public,
            local_params: Params {
                version: protocol::P3_VERSION,
                codec_profiles: 1,
                width: 1920,
                height: 1080,
                fps_num: 60,
                fps_den: 1,
                strip_count: 1,
                mtu_width: protocol::P2_DEFAULT_MTU_WIDTH,
                ..Default::default()
            },
            ..Config::default()
        };
        let mut s = Session::new(&cfg).unwrap();
        s.media_keys = MediaContext::new(
            &[0x11; 32],
            &[0x22; 32],
            9,
            prism_crypto::AeadAlg::Aes128Gcm,
            0,
            1_000,
        )
        .unwrap();
        s.has_media_keys = true;
        s.state = State::Established;
        s.agreed.mtu_width = protocol::P2_DEFAULT_MTU_WIDTH;

        let probe_body = [0u8; 512];
        let mut pkt = [0u8; 1024];
        let mut sender_keys = s.media_keys.clone();
        let len = media::encode_control(
            protocol::CtrlType::MtuProbe as u8,
            0,
            &probe_body,
            0,
            protocol::P2_DEFAULT_MTU_WIDTH,
            protocol::flags::AUTH,
            0,
            Some(&mut sender_keys),
            &mut pkt,
        )
        .unwrap();
        let mut reply = [0u8; 256];
        let rlen = on_control(&mut s, &pkt[..len], 1_000, Some(&mut reply)).unwrap();
        assert!(rlen > 0);
    }

    fn probe_pair() -> (Session, Session) {
        use crate::negotiation::Params;

        fn established(is_initiator: bool) -> Session {
            use crate::noise;
            use crate::session::Config;

            let a = noise::test_keypair_increment(0x10);
            let b = noise::test_keypair_increment(0x30);
            let (local_static, peer_static) = if is_initiator {
                (a, b.public)
            } else {
                (b, a.public)
            };
            let cfg = Config {
                is_initiator,
                local_static,
                peer_static,
                local_params: Params {
                    version: protocol::P3_VERSION,
                    codec_profiles: 1,
                    width: 1920,
                    height: 1080,
                    fps_num: 60,
                    fps_den: 1,
                    strip_count: 1,
                    mtu_width: protocol::P2_DEFAULT_MTU_WIDTH,
                    ..Default::default()
                },
                ..Config::default()
            };
            let mut s = Session::new(&cfg).unwrap();
            s.media_keys = MediaContext::new(
                &[0x11; 32],
                &[0x22; 32],
                9,
                prism_crypto::AeadAlg::Aes128Gcm,
                0,
                1_000,
            )
            .unwrap();
            s.has_media_keys = true;
            s.state = State::Established;
            s.agreed.mtu_width = protocol::P2_DEFAULT_MTU_WIDTH;
            s.state_enter_ns = 1_000;
            s.last_rx_ns = 1_000;
            s.last_tx_ns = 1_000;
            s.last_retransmit_ns = 1_000;
            s.last_tick_ns = 1_000;
            s
        }
        (established(true), established(false))
    }

    struct FixedRandom;
    impl prism_core::random::RandomSource for FixedRandom {
        fn fill(&mut self, out: &mut [u8]) -> Result<(), Status> {
            out.fill(7);
            Ok(())
        }
    }

    #[test]
    fn mtu_probe_ack_confirms_only_the_matching_width() {
        let (mut a, mut b) = probe_pair();

        let mut pkt = [0u8; 2048];
        let len = emit_mtu_probe(&mut a, 1200, 1_000, &mut pkt).unwrap();
        // CONTROL overhead is 44 bytes; a media datagram at width 1200 is
        // 1240 bytes on the wire, so the padded probe must match it exactly.
        assert_eq!(1240, len);
        assert_eq!(Some(1200), a.pending_mtu_probe_width());
        // One outstanding probe at a time.
        assert_eq!(
            Err(Status::State.into()),
            emit_mtu_probe(&mut a, 1100, 1_001, &mut pkt)
        );
        // Widths outside the negotiated bound are refused before sending.
        assert_eq!(
            Err(Status::Invalid.into()),
            emit_mtu_probe(&mut a, 1400, 1_001, &mut pkt)
        );

        // A responder-side KEEPALIVE confirms nothing.
        let mut ka = [0u8; 256];
        let mut bkeys = b.media_keys.clone();
        let klen = media::encode_control(
            protocol::CtrlType::Keepalive as u8,
            0,
            &[],
            7,
            protocol::P2_DEFAULT_MTU_WIDTH,
            protocol::flags::AUTH,
            1,
            Some(&mut bkeys),
            &mut ka,
        )
        .unwrap();
        let _ = on_control(&mut a, &ka[..klen], 1_000, None).unwrap();
        assert_eq!(Some(1200), a.pending_mtu_probe_width());
        assert_eq!(None, a.confirmed_mtu_width());

        // The responder acks the probe; feeding the ack back confirms it.
        let mut reply = [0u8; 512];
        let rlen = on_control(&mut b, &pkt[..len], 1_000, Some(&mut reply)).unwrap();
        assert!(rlen > 0);
        let _ = on_control(&mut a, &reply[..rlen], 1_000, None).unwrap();
        assert_eq!(None, a.pending_mtu_probe_width());
        assert_eq!(Some(1200), a.confirmed_mtu_width());
    }

    #[test]
    fn mtu_probe_ack_with_wrong_id_is_ignored() {
        let (mut a, b) = probe_pair();
        let mut pkt = [0u8; 2048];
        let _ = emit_mtu_probe(&mut a, 1200, 1_000, &mut pkt).unwrap();

        // Forge an ack echoing width 1200 but a non-matching probe id.
        let mut bad_ack = [0u8; 4];
        bad_ack[0..2].copy_from_slice(&999u16.to_be_bytes());
        bad_ack[2..4].copy_from_slice(&1200u16.to_be_bytes());
        let mut forged = [0u8; 256];
        let mut bkeys = b.media_keys.clone();
        let flen = media::encode_control(
            protocol::CtrlType::MtuProbeAck as u8,
            0,
            &bad_ack,
            3,
            protocol::P2_DEFAULT_MTU_WIDTH,
            protocol::flags::AUTH,
            1,
            Some(&mut bkeys),
            &mut forged,
        )
        .unwrap();
        let _ = on_control(&mut a, &forged[..flen], 1_000, None).unwrap();
        assert_eq!(Some(1200), a.pending_mtu_probe_width());
        assert_eq!(None, a.confirmed_mtu_width());
    }

    #[test]
    fn unacknowledged_probe_is_retransmitted_a_bounded_number_of_times() {
        let (mut a, _) = probe_pair();
        let mut pkt = [0u8; 2048];
        let _ = emit_mtu_probe(&mut a, 1200, 1_000, &mut pkt).unwrap();

        let mut rng = FixedRandom;
        let mut out = [0u8; 2048];
        let retry_at = 1_000 + crate::session::MTU_PROBE_TIMEOUT_NS;
        let n = a.tick(&mut rng, retry_at, &mut out).unwrap();
        assert!(n > 0, "tick must retransmit the unacknowledged probe");
        assert_eq!(Some(1200), a.pending_mtu_probe_width());

        // After the bounded retries the probe is abandoned, not resent
        // forever, and no width was ever confirmed.
        let mut now = retry_at;
        for _ in 0..=crate::session::MTU_PROBE_MAX_RETRIES {
            now += crate::session::MTU_PROBE_TIMEOUT_NS;
            let _ = a.tick(&mut rng, now, &mut out).unwrap();
        }
        assert_eq!(None, a.pending_mtu_probe_width());
        assert_eq!(None, a.confirmed_mtu_width());
    }
}
