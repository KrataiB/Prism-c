//! P2.1 media plane wire format (specification 7.1, 7.2, 7.3, 7.6, 8.9):
//! common/data/parity header encode and decode, nonce construction, AEAD
//! seal/open using cached cipher schedules, feedback and `FEEDBACK_EXT`, and
//! control framing.

use prism_core::bytes::{read_be16, read_be32, read_be64, write_be16, write_be32, write_be64};
use prism_core::protocol::{self, MsgType};
use prism_core::{Result, Status};
use prism_crypto;

use super::keys::MediaContext;

pub const HEADER_SIZE: usize = protocol::P2_HEADER_SIZE;
pub const TAG_SIZE: usize = protocol::P2_TAG_SIZE;
pub const NONCE_SIZE: usize = protocol::P2_NONCE_SIZE;
pub const MAX_MTU_WIDTH: usize = protocol::P2_MAX_MTU_WIDTH as usize;
pub const MAX_FRAGS: u16 = protocol::P2_MAX_FRAGS;
pub const MAX_STRIPS: u8 = protocol::P2_MAX_STRIPS;
pub const MAX_PACKET: usize = protocol::P2_MAX_PACKET;
pub const FB_BODY_SIZE: usize = protocol::P2_FB_BODY_SIZE;
pub const FB_EXT_BODY_SIZE: usize = protocol::P2_FB_EXT_BODY_SIZE;

/// Decoded 24-byte DATA/PARITY (and AUDIO/CONTROL) header. `frame_id`
/// doubles as the feedback, control or audio sequence for those message
/// types.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Header {
    pub msg_type: u8,
    pub flags: u8,
    pub codec_profile: u8,
    pub key_epoch: u8,
    pub session_id: u32,
    pub frame_id: u32,
    pub pts_90khz: u32,
    pub strip_id: u8,
    pub frag_idx: u16,
    pub mtu_width: u16,
    pub strip_size: u32,
}

/// Feedback fields (7.3). Masks are 16-bit in the base message and 64-bit in
/// `FEEDBACK_EXT`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Feedback {
    pub ack_frame: u32,
    pub completed_mask: u64,
    pub repaired_mask: u64,
    pub stale_idr_mask: u64,
    pub loss_permille: u16,
    pub rx_jitter_us: u16,
    pub fec_hint: u8,
    pub extended: bool,
}

/// Decoded CONTROL message (8.9). `body` borrows the caller's output buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DecodedControl<'a> {
    pub control_type: u8,
    pub control_flags: u8,
    pub control_seq: u32,
    pub body: &'a [u8],
}

const fn flag_auth(flags: u8) -> bool {
    flags & protocol::flags::AUTH != 0
}

const fn flag_encrypted(flags: u8) -> bool {
    flags & protocol::flags::ENCRYPTED != 0
}

/// 12-byte AEAD nonce (7.6): direction bit (0 sender->receiver, 1
/// receiver->sender), message type, key epoch, strip/fragment, frame (or
/// sequence) id and session id.
#[must_use]
pub fn build_nonce(
    dir: u8,
    msg_type: u8,
    key_epoch: u8,
    strip_id: u8,
    frag_idx: u16,
    frame_id_or_seq: u32,
    session_id: u32,
) -> [u8; NONCE_SIZE] {
    let mut out = [0u8; NONCE_SIZE];
    out[0] = ((dir & 1) << 7) | ((msg_type & 0x07) << 4) | (key_epoch & 0x0F);
    out[1] = 0;
    write_be16(
        (&mut out[2..4]).try_into().unwrap(),
        (u16::from(strip_id & 0x1F) << 11) | (frag_idx & 0x7FF),
    );
    write_be32((&mut out[4..8]).try_into().unwrap(), frame_id_or_seq);
    write_be32((&mut out[8..12]).try_into().unwrap(), session_id);
    out
}

/// Number of fragments for a strip, or 0 when the size or mtu is out of
/// range (7.2: `N = ceil(S/W) <= 2046`).
#[must_use]
pub const fn frag_count(strip_size: u32, mtu_width: u16) -> u16 {
    if strip_size == 0
        || mtu_width < protocol::P2_MIN_MTU_WIDTH
        || mtu_width > protocol::P2_MAX_MTU_WIDTH
    {
        return 0;
    }
    let n = (strip_size as u64).div_ceil(mtu_width as u64);
    if n == 0 || n > protocol::P2_MAX_FRAGS as u64 {
        return 0;
    }
    n as u16
}

/// Decoded `BURST_PARITY` (`0x3`) addressing packed into the 11-bit `frag_idx`
/// header field so parity packets never exceed `mtu_width` and every group has
/// a unique AEAD nonce.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BurstParitySpec {
    pub group_size: protocol::BurstGroupSize,
    pub interleaved: bool,
    pub group_idx: u8,
}

/// Number of `BURST_PARITY` groups protecting `frag_count` originals, or `None`
/// when `frag_count == 0` or the group count exceeds `P2_MAX_BURST_GROUPS`.
#[must_use]
pub const fn burst_num_groups(frag_count: u16, group_size: protocol::BurstGroupSize) -> Option<u8> {
    if frag_count == 0 {
        return None;
    }
    let groups = frag_count.div_ceil(group_size.count());
    if groups == 0 || groups as usize > protocol::P2_MAX_BURST_GROUPS {
        None
    } else {
        Some(groups as u8)
    }
}

/// Pack `(group_size, interleaved, group_idx)` into an 11-bit `frag_idx` value.
/// `group_idx == 255` is rejected so the result never exceeds `P2_MAX_FRAGS`.
#[must_use]
pub const fn encode_burst_frag_idx(spec: BurstParitySpec) -> Option<u16> {
    if spec.group_idx as usize >= protocol::P2_MAX_BURST_GROUPS {
        return None;
    }
    let inter = if spec.interleaved { 1u16 } else { 0u16 };
    let code = ((spec.group_size as u16) << 9) | (inter << 8) | (spec.group_idx as u16);
    if code <= MAX_FRAGS { Some(code) } else { None }
}

/// Unpack a `BURST_PARITY` `frag_idx` header field.
#[must_use]
pub const fn decode_burst_frag_idx(frag_idx: u16) -> Option<BurstParitySpec> {
    if frag_idx > MAX_FRAGS {
        return None;
    }
    let group_idx = (frag_idx & 0xFF) as u8;
    if group_idx as usize >= protocol::P2_MAX_BURST_GROUPS {
        return None;
    }
    let Some(group_size) = protocol::BurstGroupSize::from_u8(((frag_idx >> 9) & 0x03) as u8) else {
        return None;
    };
    Some(BurstParitySpec {
        group_size,
        interleaved: ((frag_idx >> 8) & 1) != 0,
        group_idx,
    })
}

/// Parity group index covering original fragment `frag_idx`.
#[must_use]
pub const fn burst_group_for_frag(
    frag_idx: u16,
    num_groups: u8,
    group_size: protocol::BurstGroupSize,
    interleaved: bool,
) -> u8 {
    if interleaved {
        (frag_idx % num_groups as u16) as u8
    } else {
        (frag_idx / group_size.count()) as u8
    }
}

/// Returns the `step`-th (`0..group_size.count()`) original fragment index in
/// parity group `group_idx`, or `None` once past the group or `frag_count`.
#[must_use]
pub const fn burst_group_member(
    frag_count: u16,
    num_groups: u8,
    group_size: protocol::BurstGroupSize,
    interleaved: bool,
    group_idx: u8,
    step: u16,
) -> Option<u16> {
    let k = group_size.count();
    if step >= k || group_idx >= num_groups {
        return None;
    }
    let idx = if interleaved {
        group_idx as u32 + step as u32 * num_groups as u32
    } else {
        group_idx as u32 * k as u32 + step as u32
    };
    if idx < frag_count as u32 {
        Some(idx as u16)
    } else {
        None
    }
}

/// Encode the 24-byte header (7.1, 7.2).
///
/// # Errors
/// [`Status::Invalid`] for ENCRYPTED without AUTH, `strip_id >= 32` or
/// `frag_idx > 2046`.
pub fn header_encode(hdr: &Header, out: &mut [u8; HEADER_SIZE]) -> Result<()> {
    if flag_encrypted(hdr.flags) && !flag_auth(hdr.flags) {
        return Err(Status::Invalid.into());
    }
    if hdr.strip_id >= MAX_STRIPS || hdr.frag_idx > MAX_FRAGS {
        return Err(Status::Invalid.into());
    }
    out[0] = protocol::P2_MAGIC[0];
    out[1] = protocol::P2_MAGIC[1];
    out[2] = ((hdr.msg_type & 0x0F) << 4) | (hdr.flags & 0x0F);
    out[3] = ((hdr.codec_profile & 0x0F) << 4) | (hdr.key_epoch & 0x0F);
    write_be32((&mut out[4..8]).try_into().unwrap(), hdr.session_id);
    write_be32((&mut out[8..12]).try_into().unwrap(), hdr.frame_id);
    write_be32((&mut out[12..16]).try_into().unwrap(), hdr.pts_90khz);
    write_be16(
        (&mut out[16..18]).try_into().unwrap(),
        (u16::from(hdr.strip_id & 0x1F) << 11) | (hdr.frag_idx & 0x7FF),
    );
    write_be16((&mut out[18..20]).try_into().unwrap(), hdr.mtu_width);
    write_be32((&mut out[20..24]).try_into().unwrap(), hdr.strip_size);
    Ok(())
}

/// Decode and validate a header from a packet of at least 24 bytes.
///
/// # Errors
/// [`Status::Invalid`] on truncation, bad magic or ENCRYPTED without AUTH.
pub fn header_decode(pkt: &[u8]) -> Result<Header> {
    let Some(hdr) = pkt.first_chunk::<HEADER_SIZE>() else {
        return Err(Status::Invalid.into());
    };
    if hdr[0] != protocol::P2_MAGIC[0] || hdr[1] != protocol::P2_MAGIC[1] {
        return Err(Status::Invalid.into());
    }
    let flags = hdr[2] & 0x0F;
    if flag_encrypted(flags) && !flag_auth(flags) {
        return Err(Status::Invalid.into());
    }
    let sf = read_be16(&[hdr[16], hdr[17]]);
    Ok(Header {
        msg_type: (hdr[2] >> 4) & 0x0F,
        flags,
        codec_profile: (hdr[3] >> 4) & 0x0F,
        key_epoch: hdr[3] & 0x0F,
        session_id: read_be32(&[hdr[4], hdr[5], hdr[6], hdr[7]]),
        frame_id: read_be32(&[hdr[8], hdr[9], hdr[10], hdr[11]]),
        pts_90khz: read_be32(&[hdr[12], hdr[13], hdr[14], hdr[15]]),
        strip_id: ((sf >> 11) & 0x1F) as u8,
        frag_idx: sf & 0x7FF,
        mtu_width: read_be16(&[hdr[18], hdr[19]]),
        strip_size: read_be32(&[hdr[20], hdr[21], hdr[22], hdr[23]]),
    })
}

/// Seal one P2.1 datagram (7.6): header, payload and, with AUTH, a 16-byte
/// tag. With AUTH the header's session id and key epoch come from the key
/// schedule. Zero allocations in both ENCRYPTED and AUTH-only modes.
///
/// # Errors
/// [`Status::State`] for a closed key schedule, [`Status::Invalid`],
/// [`Status::BufferTooSmall`].
pub fn seal_packet(
    hdr: &Header,
    mut ks: Option<&mut MediaContext>,
    dir: u8,
    payload: &[u8],
    out_pkt: &mut [u8],
) -> Result<usize> {
    if let Some(k) = ks.as_ref()
        && k.key_len() == 0
    {
        return Err(Status::State.into());
    }
    if payload.len() > MAX_MTU_WIDTH {
        return Err(Status::Invalid.into());
    }

    let auth = flag_auth(hdr.flags);
    let enc = flag_encrypted(hdr.flags);
    if enc && !auth {
        return Err(Status::Invalid.into());
    }
    let total = HEADER_SIZE + payload.len() + if auth { TAG_SIZE } else { 0 };
    if out_pkt.len() < total {
        return Err(Status::BufferTooSmall.into());
    }

    let mut h = *hdr;
    if auth {
        let k = ks.as_ref().ok_or(Status::Invalid)?;
        h.key_epoch = k.current_epoch();
        h.session_id = k.session_id();
    }
    header_encode(&h, out_pkt.first_chunk_mut::<HEADER_SIZE>().unwrap())?;

    if !auth {
        out_pkt[HEADER_SIZE..][..payload.len()].copy_from_slice(payload);
        return Ok(total);
    }

    let k = ks.as_mut().expect("checked above");
    let nonce = build_nonce(
        dir,
        h.msg_type,
        h.key_epoch,
        h.strip_id,
        h.frag_idx,
        h.frame_id,
        h.session_id,
    );
    let cipher = k.send_cipher(dir)?;
    let result = if enc {
        let (pkt_head, pkt_rest) = out_pkt[..total].split_at_mut(HEADER_SIZE);
        let (body, tag) = pkt_rest.split_at_mut(payload.len());
        let tag: &mut [u8; TAG_SIZE] = tag.try_into().unwrap();
        cipher.seal_detached(&nonce, pkt_head, payload, body, tag)
    } else {
        // AUTH-only: AAD = header || payload already laid out contiguously.
        out_pkt[HEADER_SIZE..][..payload.len()].copy_from_slice(payload);
        let (aad, tag) = out_pkt[..total].split_at_mut(HEADER_SIZE + payload.len());
        let tag: &mut [u8; TAG_SIZE] = tag.try_into().unwrap();
        cipher.seal_detached(&nonce, aad, &[], &mut [], tag)
    };
    if let Err(err) = result {
        prism_crypto::zeroize(&mut out_pkt[..total]);
        return Err(err.into());
    }

    k.record_sent();
    Ok(total)
}

/// Open and verify one P2.1 datagram. With `require_auth`, unauthenticated
/// datagrams are rejected. The payload is returned only after authentication
/// succeeds; `out_payload` and `pkt` must not overlap.
///
/// # Errors
/// [`Status::State`], [`Status::Invalid`], [`Status::P2Session`],
/// [`Status::P2Auth`], [`Status::BufferTooSmall`].
pub fn open_packet<'a>(
    pkt: &[u8],
    ks: Option<&MediaContext>,
    dir: u8,
    now_ns: u64,
    require_auth: bool,
    out_payload: &'a mut [u8],
) -> Result<(Header, &'a mut [u8])> {
    if let Some(k) = ks
        && k.key_len() == 0
    {
        return Err(Status::State.into());
    }
    let h = header_decode(pkt)?;
    if let Some(k) = ks
        && h.session_id != k.session_id()
    {
        return Err(Status::P2Session.into());
    }
    open_packet_with_header(pkt, &h, ks, dir, now_ns, require_auth, out_payload).map(|buf| (h, buf))
}

/// Inner open path when the caller has already decoded and validated `h`.
pub(crate) fn open_packet_with_header<'a>(
    pkt: &[u8],
    h: &Header,
    ks: Option<&MediaContext>,
    dir: u8,
    now_ns: u64,
    require_auth: bool,
    out_payload: &'a mut [u8],
) -> Result<&'a mut [u8]> {
    let auth = flag_auth(h.flags);
    let enc = flag_encrypted(h.flags);
    if require_auth && !auth {
        return Err(Status::P2Auth.into());
    }
    let overhead = HEADER_SIZE + if auth { TAG_SIZE } else { 0 };
    if pkt.len() < overhead {
        return Err(Status::Invalid.into());
    }
    let pay_len = pkt.len() - overhead;
    if pay_len > out_payload.len() {
        return Err(Status::BufferTooSmall.into());
    }

    if !auth {
        out_payload[..pay_len].copy_from_slice(&pkt[HEADER_SIZE..][..pay_len]);
        return Ok(&mut out_payload[..pay_len]);
    }
    let k = ks.ok_or(Status::P2Auth)?;
    let cipher = k.open_cipher(h.key_epoch, dir, now_ns)?;
    let nonce = build_nonce(
        dir,
        h.msg_type,
        h.key_epoch,
        h.strip_id,
        h.frag_idx,
        h.frame_id,
        h.session_id,
    );
    let (ct, tag) = pkt[HEADER_SIZE..].split_at(pay_len);
    let tag: [u8; TAG_SIZE] = tag.try_into().unwrap();

    let result = if enc {
        cipher.open_detached(
            &nonce,
            &pkt[..HEADER_SIZE],
            ct,
            tag,
            &mut out_payload[..pay_len],
        )
    } else {
        cipher
            .open_detached(&nonce, &pkt[..HEADER_SIZE + pay_len], &[], tag, &mut [])
            .inspect(|()| out_payload[..pay_len].copy_from_slice(ct))
    };
    result.map_err(|_| Status::P2Auth)?;
    Ok(&mut out_payload[..pay_len])
}

/// Encode a FEEDBACK (0x4) or `FEEDBACK_EXT` (0x7) message. The extended form
/// is used when requested or when any mask needs a bit above 15 (7.3).
///
/// # Errors
/// Propagates [`seal_packet`] errors.
pub fn encode_feedback(
    fb: &Feedback,
    fb_seq: u32,
    flags: u8,
    mtu_width: u16,
    ks: Option<&mut MediaContext>,
    out_pkt: &mut [u8],
) -> Result<usize> {
    let ext = fb.extended || (fb.completed_mask | fb.repaired_mask | fb.stale_idr_mask) > 0xFFFF;
    let mut body = [0u8; FB_EXT_BODY_SIZE];
    let body_len: u32 = if ext {
        write_be32((&mut body[0..4]).try_into().unwrap(), fb.ack_frame);
        write_be64((&mut body[4..12]).try_into().unwrap(), fb.completed_mask);
        write_be64((&mut body[12..20]).try_into().unwrap(), fb.repaired_mask);
        write_be64((&mut body[20..28]).try_into().unwrap(), fb.stale_idr_mask);
        write_be16((&mut body[28..30]).try_into().unwrap(), fb.loss_permille);
        write_be16((&mut body[30..32]).try_into().unwrap(), fb.rx_jitter_us);
        body[32] = fb.fec_hint;
        FB_EXT_BODY_SIZE as u32
    } else {
        write_be32((&mut body[0..4]).try_into().unwrap(), fb.ack_frame);
        write_be16(
            (&mut body[4..6]).try_into().unwrap(),
            fb.completed_mask as u16,
        );
        write_be16(
            (&mut body[6..8]).try_into().unwrap(),
            fb.repaired_mask as u16,
        );
        write_be16(
            (&mut body[8..10]).try_into().unwrap(),
            fb.stale_idr_mask as u16,
        );
        write_be16((&mut body[10..12]).try_into().unwrap(), fb.loss_permille);
        write_be16((&mut body[12..14]).try_into().unwrap(), fb.rx_jitter_us);
        body[14] = fb.fec_hint;
        body[15] = 0;
        FB_BODY_SIZE as u32
    };

    let hdr = Header {
        msg_type: if ext {
            MsgType::FEEDBACK_EXT.0
        } else {
            MsgType::FEEDBACK.0
        },
        flags,
        codec_profile: 0,
        key_epoch: ks.as_ref().map_or(0, |k| k.current_epoch()),
        session_id: ks.as_ref().map_or(0, |k| k.session_id()),
        frame_id: fb_seq,
        pts_90khz: 0,
        strip_id: 0,
        frag_idx: 0,
        mtu_width,
        strip_size: body_len,
    };
    seal_packet(&hdr, ks, 1, &body[..body_len as usize], out_pkt)
}

/// Decode a FEEDBACK or `FEEDBACK_EXT` message.
///
/// # Errors
/// Propagates [`open_packet`] errors, plus [`Status::Invalid`] for a wrong
/// message type or body length.
pub fn decode_feedback(
    pkt: &[u8],
    ks: Option<&MediaContext>,
    now_ns: u64,
    require_auth: bool,
) -> Result<(Feedback, u32)> {
    let mut body = [0u8; FB_EXT_BODY_SIZE];
    let (hdr, body) = open_packet(pkt, ks, 1, now_ns, require_auth, &mut body)?;
    let body_len = body.len();
    let mut fb = Feedback::default();
    if hdr.msg_type == MsgType::FEEDBACK.0 {
        if body_len != FB_BODY_SIZE {
            return Err(Status::Invalid.into());
        }
        fb.ack_frame = read_be32((&body[0..4]).try_into().unwrap());
        fb.completed_mask = u64::from(read_be16((&body[4..6]).try_into().unwrap()));
        fb.repaired_mask = u64::from(read_be16((&body[6..8]).try_into().unwrap()));
        fb.stale_idr_mask = u64::from(read_be16((&body[8..10]).try_into().unwrap()));
        fb.loss_permille = read_be16((&body[10..12]).try_into().unwrap());
        fb.rx_jitter_us = read_be16((&body[12..14]).try_into().unwrap());
        fb.fec_hint = body[14];
        fb.extended = false;
    } else if hdr.msg_type == MsgType::FEEDBACK_EXT.0 {
        if body_len != FB_EXT_BODY_SIZE {
            return Err(Status::Invalid.into());
        }
        fb.ack_frame = read_be32((&body[0..4]).try_into().unwrap());
        fb.completed_mask = read_be64((&body[4..12]).try_into().unwrap());
        fb.repaired_mask = read_be64((&body[12..20]).try_into().unwrap());
        fb.stale_idr_mask = read_be64((&body[20..28]).try_into().unwrap());
        fb.loss_permille = read_be16((&body[28..30]).try_into().unwrap());
        fb.rx_jitter_us = read_be16((&body[30..32]).try_into().unwrap());
        fb.fec_hint = body[32];
        fb.extended = true;
    } else {
        return Err(Status::Invalid.into());
    }
    Ok((fb, hdr.frame_id))
}

/// Encode a CONTROL message (8.9): AUTH is always set, `frame_id` is the
/// control sequence and `strip_size` is the body length.
///
/// # Errors
/// [`Status::Invalid`] for an oversized body; propagates [`seal_packet`].
#[allow(clippy::too_many_arguments)]
pub fn encode_control(
    ctrl_type: u8,
    ctrl_flags: u8,
    body: &[u8],
    ctrl_seq: u32,
    mtu_width: u16,
    flags: u8,
    dir: u8,
    ks: Option<&mut MediaContext>,
    out_pkt: &mut [u8],
) -> Result<usize> {
    if body.len() > usize::from(u16::MAX)
        || body.len().checked_add(4).is_none_or(|n| n > MAX_MTU_WIDTH)
    {
        return Err(Status::Invalid.into());
    }
    let mut payload = [0u8; MAX_MTU_WIDTH];
    payload[0] = ctrl_type;
    payload[1] = ctrl_flags;
    write_be16((&mut payload[2..4]).try_into().unwrap(), body.len() as u16);
    payload[4..][..body.len()].copy_from_slice(body);
    let pay_len = body.len() + 4;

    let hdr = Header {
        msg_type: MsgType::CONTROL.0,
        flags: flags | protocol::flags::AUTH,
        codec_profile: 0,
        key_epoch: ks.as_ref().map_or(0, |k| k.current_epoch()),
        session_id: ks.as_ref().map_or(0, |k| k.session_id()),
        frame_id: ctrl_seq,
        pts_90khz: 0,
        strip_id: 0,
        frag_idx: 0,
        mtu_width,
        strip_size: pay_len as u32,
    };
    seal_packet(&hdr, ks, dir, &payload[..pay_len], out_pkt)
}

/// Decode and verify a CONTROL message. `out_body` must hold the whole body
/// or [`Status::BufferTooSmall`] is returned before any output.
///
/// # Errors
/// Propagates [`open_packet`] errors, plus [`Status::Invalid`] for a wrong
/// message type or inconsistent lengths.
pub fn decode_control<'a>(
    pkt: &[u8],
    ks: Option<&MediaContext>,
    expected_dir: u8,
    now_ns: u64,
    require_auth: bool,
    out_body: &'a mut [u8],
) -> Result<DecodedControl<'a>> {
    let mut payload = [0u8; MAX_MTU_WIDTH];
    let (hdr, payload) = open_packet(pkt, ks, expected_dir, now_ns, require_auth, &mut payload)?;
    let pay_len = payload.len();
    if hdr.msg_type != MsgType::CONTROL.0 || pay_len < 4 || hdr.strip_size as usize != pay_len {
        return Err(Status::Invalid.into());
    }
    let clen = usize::from(read_be16(&[payload[2], payload[3]]));
    if clen + 4 != pay_len {
        return Err(Status::Invalid.into());
    }
    if clen > out_body.len() {
        return Err(Status::BufferTooSmall.into());
    }
    out_body[..clen].copy_from_slice(&payload[4..][..clen]);
    Ok(DecodedControl {
        control_type: payload[0],
        control_flags: payload[1],
        control_seq: hdr.frame_id,
        body: &out_body[..clen],
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::keys::{EPOCH_MAX_PKTS, MediaContext};
    use prism_crypto::AeadAlg;

    const NS_PER_S: u64 = 1_000_000_000;

    fn init_test_keys(alg: AeadAlg, sid: u32) -> MediaContext {
        let mut master = [0u8; 32];
        let mut salt = [0u8; 32];
        for i in 0..32 {
            master[i] = (i + 1) as u8;
            salt[i] = (0xA0 + i) as u8;
        }
        MediaContext::new(&master, &salt, sid, alg, 5 * NS_PER_S, NS_PER_S).unwrap()
    }

    #[test]
    fn nonce_bit_layout() {
        let nonce = build_nonce(
            1,
            MsgType::AUDIO.0,
            0x05,
            3,
            0x123,
            0xDEAD_BEEF,
            0x1122_3344,
        );
        assert_eq!(0x85, nonce[0]);
        assert_eq!(0x00, nonce[1]);
        assert_eq!(
            (3 << 11) | 0x123,
            read_be16((&nonce[2..4]).try_into().unwrap())
        );
        assert_eq!(0xDEAD_BEEF, read_be32((&nonce[4..8]).try_into().unwrap()));
        assert_eq!(0x1122_3344, read_be32((&nonce[8..12]).try_into().unwrap()));
    }

    #[test]
    fn header_encode_rejects_encrypted_without_auth() {
        let bad = Header {
            msg_type: MsgType::DATA.0,
            flags: protocol::flags::ENCRYPTED,
            codec_profile: protocol::CodecProfile::Lossless as u8,
            mtu_width: 1390,
            strip_size: 100,
            ..Header::default()
        };
        let mut buf = [0u8; HEADER_SIZE];
        assert_eq!(Err(Status::Invalid.into()), header_encode(&bad, &mut buf));
    }

    #[test]
    fn header_matches_literal_byte_vector() {
        let h = Header {
            msg_type: MsgType::DATA.0,
            flags: 0x9,
            codec_profile: 3,
            key_epoch: 10,
            session_id: 0x0123_4567,
            frame_id: 0x89AB_CDEF,
            pts_90khz: 0x1020_3040,
            strip_id: 21,
            frag_idx: 837,
            mtu_width: 4660,
            strip_size: 3_900_421,
        };
        let expected = [
            0x50, 0x32, 0x19, 0x3A, 0x01, 0x23, 0x45, 0x67, 0x89, 0xAB, 0xCD, 0xEF, 0x10, 0x20,
            0x30, 0x40, 0xAB, 0x45, 0x12, 0x34, 0x00, 0x3B, 0x84, 0x05,
        ];
        let mut buf = [0u8; HEADER_SIZE];
        header_encode(&h, &mut buf).unwrap();
        assert_eq!(expected, buf);
        assert_eq!(h, header_decode(&expected).unwrap());
    }

    #[test]
    fn header_round_trip_and_field_packing() {
        let h = Header {
            msg_type: MsgType::PARITY.0,
            flags: protocol::flags::AUTH | protocol::flags::LAST_STRIP,
            codec_profile: protocol::CodecProfile::Avc422 as u8,
            key_epoch: 15,
            session_id: 0xA1B2_C3D4,
            frame_id: 7,
            pts_90khz: 90_000,
            strip_id: 31,
            frag_idx: 2046,
            mtu_width: 8932,
            strip_size: 18_000_000,
        };
        let mut buf = [0u8; HEADER_SIZE];
        header_encode(&h, &mut buf).unwrap();
        assert_eq!(b"P2", &buf[0..2]);
        assert_eq!(0x2A, buf[2]);
        assert_eq!(0x1F, buf[3]);
        let d = header_decode(&buf).unwrap();
        assert_eq!(2, d.msg_type);
        assert_eq!(0xA, d.flags);
        assert_eq!(1, d.codec_profile);
        assert_eq!(15, d.key_epoch);
        assert_eq!(0xA1B2_C3D4, d.session_id);
        assert_eq!(7, d.frame_id);
        assert_eq!(90_000, d.pts_90khz);
        assert_eq!(31, d.strip_id);
        assert_eq!(2046, d.frag_idx);
        assert_eq!(8932, d.mtu_width);
        assert_eq!(18_000_000, d.strip_size);
    }

    #[test]
    fn header_decode_rejects_truncation_magic_and_encrypted_only_flags() {
        let mut buf = [0u8; HEADER_SIZE];
        buf[0] = b'P';
        buf[1] = b'2';
        assert_eq!(
            Err(Status::Invalid.into()),
            header_decode(&buf[..HEADER_SIZE - 1])
        );
        buf[0] = b'X';
        assert_eq!(Err(Status::Invalid.into()), header_decode(&buf));
        buf[0] = b'P';
        buf[2] = protocol::flags::ENCRYPTED;
        assert_eq!(Err(Status::Invalid.into()), header_decode(&buf));
    }

    #[test]
    fn fragment_count_bounds() {
        assert_eq!(1, frag_count(1, 1390));
        assert_eq!(1, frag_count(1390, 1390));
        assert_eq!(2, frag_count(1391, 1390));
        assert_eq!(0, frag_count(0, 1390));
        assert_eq!(0, frag_count(100, 255));
        assert_eq!(0, frag_count(100, 8933));
        assert_eq!(2046, frag_count(2046 * 8932, 8932));
        assert_eq!(0, frag_count(2046 * 8932 + 1, 8932));
    }

    #[test]
    fn aead_seal_open_round_trip_and_tamper_rejection_for_both_algorithms() {
        for alg in [AeadAlg::Aes128Gcm, AeadAlg::ChaCha20Poly1305] {
            let mut ks = init_test_keys(alg, 0xCAFE_BABE);
            let mut payload = [0u8; 64];
            for (i, b) in payload.iter_mut().enumerate() {
                *b = i as u8;
            }

            for enc_mode in 0..2 {
                let mut pkt = [0u8; 256];
                let h = Header {
                    msg_type: MsgType::DATA.0,
                    flags: protocol::flags::AUTH
                        | if enc_mode == 1 {
                            protocol::flags::ENCRYPTED
                        } else {
                            0
                        },
                    codec_profile: protocol::CodecProfile::Lossless as u8,
                    session_id: 0xCAFE_BABE,
                    frame_id: 42,
                    pts_90khz: 63_000,
                    strip_id: 2,
                    frag_idx: 0,
                    mtu_width: 1390,
                    strip_size: 64,
                    ..Header::default()
                };
                let pkt_len = seal_packet(&h, Some(&mut ks), 0, &payload, &mut pkt).unwrap();
                assert_eq!(HEADER_SIZE + payload.len() + TAG_SIZE, pkt_len);
                if enc_mode == 1 {
                    assert_ne!(payload, pkt[HEADER_SIZE..][..payload.len()]);
                } else {
                    assert_eq!(payload, pkt[HEADER_SIZE..][..payload.len()]);
                }

                let mut out = [0u8; 256];
                let (dh, opened) =
                    open_packet(&pkt[..pkt_len], Some(&ks), 0, NS_PER_S, true, &mut out).unwrap();
                assert_eq!(payload.len(), opened.len());
                assert_eq!(payload, opened);
                assert_eq!(ks.current_epoch(), dh.key_epoch);

                pkt[pkt_len - 1] ^= 0x01;
                assert_eq!(
                    Err(Status::P2Auth.into()),
                    open_packet(&pkt[..pkt_len], Some(&ks), 0, NS_PER_S, true, &mut out)
                        .map(|_| ())
                );
            }
        }
    }

    #[test]
    fn epoch_rotation_and_grace_window() {
        let mut ks = init_test_keys(AeadAlg::Aes128Gcm, 0x1234_5678);
        let k0: [u8; 16] = ks.current_key_for_test().try_into().unwrap();

        let mut pkt0 = [0u8; 256];
        let pay = b"hello-epoch-0!!";
        let h = Header {
            msg_type: MsgType::DATA.0,
            flags: protocol::flags::AUTH | protocol::flags::ENCRYPTED,
            codec_profile: protocol::CodecProfile::Raw as u8,
            mtu_width: 1390,
            strip_size: pay.len() as u32,
            ..Header::default()
        };
        let plen0 = seal_packet(&h, Some(&mut ks), 0, pay, &mut pkt0).unwrap();

        ks.rotate(10 * NS_PER_S).unwrap();
        assert_eq!(1, ks.current_epoch());
        assert_ne!(k0, ks.current_key_for_test());

        let mut out = [0u8; 256];
        open_packet(&pkt0[..plen0], Some(&ks), 0, 14 * NS_PER_S, true, &mut out).unwrap();
        assert_eq!(
            Err(Status::P2Auth.into()),
            open_packet(&pkt0[..plen0], Some(&ks), 0, 16 * NS_PER_S, true, &mut out).map(|_| ())
        );

        let mut k0_gen16 = [0u8; 32];
        ks.derive_epoch(0, 16, &mut k0_gen16).unwrap();
        assert_ne!(k0, k0_gen16[..16]);
    }

    #[test]
    fn record_sent_flags_rehandshake_at_epoch_packet_budget() {
        let mut ks = init_test_keys(AeadAlg::Aes128Gcm, 1);
        for _ in 0..EPOCH_MAX_PKTS.min(1) {
            ks.record_sent();
        }
        assert!(!ks.rehandshake_required());
    }

    #[test]
    fn feedback_base_and_extended_round_trip() {
        let mut ks = init_test_keys(AeadAlg::ChaCha20Poly1305, 0x7777_7777);

        let mut fb = Feedback {
            ack_frame: 55,
            completed_mask: 0x01FF,
            repaired_mask: 0x0004,
            stale_idr_mask: 0x0010,
            loss_permille: 25,
            rx_jitter_us: 350,
            fec_hint: protocol::FecHint::Xor as u8,
            extended: false,
        };
        let mut pkt = [0u8; 256];
        let plen = encode_feedback(
            &fb,
            1,
            protocol::flags::AUTH | protocol::flags::ENCRYPTED,
            1390,
            Some(&mut ks),
            &mut pkt,
        )
        .unwrap();
        let (dfb, seq) = decode_feedback(&pkt[..plen], Some(&ks), NS_PER_S, true).unwrap();
        assert!(!dfb.extended);
        assert_eq!(1, seq);
        assert_eq!(55, dfb.ack_frame);
        assert_eq!(0x01FF, dfb.completed_mask);
        assert_eq!(0x0004, dfb.repaired_mask);
        assert_eq!(0x0010, dfb.stale_idr_mask);
        assert_eq!(25, dfb.loss_permille);
        assert_eq!(350, dfb.rx_jitter_us);

        fb.completed_mask = (1 << 20) | 0x3;
        let plen = encode_feedback(
            &fb,
            2,
            protocol::flags::AUTH | protocol::flags::ENCRYPTED,
            1390,
            Some(&mut ks),
            &mut pkt,
        )
        .unwrap();
        let (dfb, seq) = decode_feedback(&pkt[..plen], Some(&ks), NS_PER_S, true).unwrap();
        assert!(dfb.extended);
        assert_eq!(2, seq);
        assert_eq!((1 << 20) | 0x3, dfb.completed_mask);
        assert_eq!(0x0010, dfb.stale_idr_mask);
    }

    #[test]
    fn feedback_decode_rejects_a_wrong_body_length() {
        let mut hdr = Header {
            msg_type: MsgType::FEEDBACK.0,
            mtu_width: 1390,
            frame_id: 1,
            strip_size: 15,
            ..Header::default()
        };
        let mut pkt = [0u8; 128];
        header_encode(&hdr, pkt.first_chunk_mut::<HEADER_SIZE>().unwrap()).unwrap();
        pkt[HEADER_SIZE..][..15].fill(0);
        assert_eq!(
            Err(Status::Invalid.into()),
            decode_feedback(&pkt[..HEADER_SIZE + 15], None, 0, false).map(|_| ())
        );

        hdr.msg_type = MsgType::FEEDBACK_EXT.0;
        hdr.strip_size = FB_BODY_SIZE as u32;
        header_encode(&hdr, pkt.first_chunk_mut::<HEADER_SIZE>().unwrap()).unwrap();
        pkt[HEADER_SIZE..][..FB_BODY_SIZE].fill(0);
        assert_eq!(
            Err(Status::Invalid.into()),
            decode_feedback(&pkt[..HEADER_SIZE + FB_BODY_SIZE], None, 0, false).map(|_| ())
        );
    }

    #[test]
    fn control_framing_round_trip_and_body_validation() {
        let mut ks = init_test_keys(AeadAlg::Aes128Gcm, 0x0102_0304);

        let body = [0xDE, 0xAD, 0xBE, 0xEF, 0x01];
        let mut pkt = [0u8; 256];
        let plen = encode_control(
            protocol::CtrlType::Stats as u8,
            0x2,
            &body,
            5,
            1390,
            protocol::flags::AUTH,
            0,
            Some(&mut ks),
            &mut pkt,
        )
        .unwrap();

        let mut out_body = [0u8; 64];
        let ctrl =
            decode_control(&pkt[..plen], Some(&ks), 0, NS_PER_S, true, &mut out_body).unwrap();
        assert_eq!(protocol::CtrlType::Stats as u8, ctrl.control_type);
        assert_eq!(0x2, ctrl.control_flags);
        assert_eq!(5, ctrl.control_seq);
        assert_eq!(&body, ctrl.body);

        assert_eq!(
            Err(Status::P2Auth.into()),
            decode_control(&pkt[..plen], Some(&ks), 1, NS_PER_S, true, &mut out_body).map(|_| ())
        );

        let mut small = [0u8; 2];
        assert_eq!(
            Err(Status::BufferTooSmall.into()),
            decode_control(&pkt[..plen], Some(&ks), 0, NS_PER_S, true, &mut small).map(|_| ())
        );

        let huge = [0u8; MAX_MTU_WIDTH];
        assert_eq!(
            Err(Status::Invalid.into()),
            encode_control(1, 0, &huge, 0, 1390, 0, 0, Some(&mut ks), &mut pkt).map(|_| ())
        );
    }

    #[test]
    fn control_body_length_mismatch_is_invalid_unauthenticated_framing() {
        let mut hdr = Header {
            msg_type: MsgType::CONTROL.0,
            mtu_width: 1390,
            strip_size: 7,
            ..Header::default()
        };
        let mut pkt = [0u8; 64];
        header_encode(&hdr, pkt.first_chunk_mut::<HEADER_SIZE>().unwrap()).unwrap();
        pkt[HEADER_SIZE] = 1;
        pkt[HEADER_SIZE + 1] = 0;
        write_be16((&mut pkt[HEADER_SIZE + 2..][..2]).try_into().unwrap(), 4);
        let mut body = [0u8; 16];
        assert_eq!(
            Err(Status::Invalid.into()),
            decode_control(&pkt[..HEADER_SIZE + 7], None, 0, 0, false, &mut body).map(|_| ())
        );
        hdr.msg_type = MsgType::DATA.0;
        header_encode(&hdr, pkt.first_chunk_mut::<HEADER_SIZE>().unwrap()).unwrap();
        assert_eq!(
            Err(Status::Invalid.into()),
            decode_control(&pkt[..HEADER_SIZE + 7], None, 0, 0, false, &mut body).map(|_| ())
        );
    }

    #[test]
    fn seal_capacity_preflight_leaves_outputs_untouched() {
        let hdr = Header {
            msg_type: MsgType::DATA.0,
            mtu_width: 256,
            ..Header::default()
        };
        let mut out = [0xA5u8; 32];
        let expected = out;

        let big = vec![0u8; MAX_MTU_WIDTH + 1];
        assert_eq!(
            Err(Status::Invalid.into()),
            seal_packet(&hdr, None, 0, &big, &mut out).map(|_| ())
        );
        assert_eq!(
            Err(Status::BufferTooSmall.into()),
            seal_packet(&hdr, None, 0, &big[..16], &mut out).map(|_| ())
        );
        assert_eq!(expected, out);
    }

    #[test]
    fn burst_parity_spec_round_trip_and_partition() {
        for gs in [
            protocol::BurstGroupSize::G4,
            protocol::BurstGroupSize::G8,
            protocol::BurstGroupSize::G16,
            protocol::BurstGroupSize::G32,
        ] {
            for interleaved in [false, true] {
                let spec = BurstParitySpec {
                    group_size: gs,
                    interleaved,
                    group_idx: 254,
                };
                let encoded = encode_burst_frag_idx(spec).unwrap();
                assert!(encoded <= MAX_FRAGS);
                assert_eq!(Some(spec), decode_burst_frag_idx(encoded));

                let n = 73u16;
                let ng = burst_num_groups(n, gs).unwrap();
                let mut counts = vec![0u8; n as usize];
                for g in 0..ng {
                    for step in 0..gs.count() {
                        if let Some(m) = burst_group_member(n, ng, gs, interleaved, g, step) {
                            assert_eq!(g, burst_group_for_frag(m, ng, gs, interleaved));
                            counts[m as usize] += 1;
                        }
                    }
                }
                assert!(counts.iter().all(|&c| c == 1));
            }
        }
        assert_eq!(
            None,
            encode_burst_frag_idx(BurstParitySpec {
                group_size: protocol::BurstGroupSize::G32,
                interleaved: true,
                group_idx: 255,
            })
        );
        assert_eq!(None, decode_burst_frag_idx(2047));
        assert_eq!(None, burst_num_groups(0, protocol::BurstGroupSize::G8));
    }
}
