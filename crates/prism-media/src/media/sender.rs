//! P2.1 sender packetizer and LPT strip scheduler (specification 7.2, 7.9,
//! 9.1, 9.2, 9.4).
//!
//! Each strip is fragmented into `ceil(S/W)` DATA datagrams followed
//! immediately by one strip-local XOR PARITY datagram at `frag_idx = N`.
//! A frame sends strip 0 first, then the remaining strips sorted by
//! descending estimated decode time (longest processing time first). Zero
//! heap allocation per frame.

use prism_core::protocol::{self, CodecProfile, MsgType};
use prism_core::{Result, Status};

use super::keys::MediaContext;
use super::wire::{self, MAX_MTU_WIDTH, MAX_PACKET};
use crate::util::xor_into;

mod burst;
pub use burst::BurstWindow;

/// One encoded strip to transmit. `est_decode_us` is the prior-picture
/// decode time used as the LPT key.
#[derive(Clone, Copy)]
pub struct Strip<'a> {
    pub strip_id: u8,
    pub data: &'a [u8],
    pub is_idr: bool,
    pub est_decode_us: u32,
}

/// Forward error correction mode applied per strip.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FecMode {
    /// Standard P2.1 strip-local single XOR parity (`MsgType::PARITY`).
    #[default]
    StripXor,
    /// Multi-group block/interleaved XOR parity (`MsgType::BURST_PARITY`).
    ///
    /// With `interleaved: true` and `num_groups = ceil(N / group_size)`, any
    /// contiguous drop of up to `num_groups` data fragments hits each group
    /// at most once. A burst crossing into the parity packets can also lose
    /// a needed repair. [`BurstWindow`] can spread data and repairs together.
    BurstXor {
        group_size: protocol::BurstGroupSize,
        interleaved: bool,
    },
}

/// Largest encoded strip that the chosen fragment width and repair mode can carry.
#[must_use]
pub const fn max_strip_bytes(mtu_width: u16, fec: FecMode) -> usize {
    if mtu_width < protocol::P2_MIN_MTU_WIDTH || mtu_width > protocol::P2_MAX_MTU_WIDTH {
        return 0;
    }
    let max = wire::MAX_FRAGS as usize;
    let fragments = match fec {
        FecMode::StripXor => max,
        FecMode::BurstXor { group_size, .. } => {
            let grouped = protocol::P2_MAX_BURST_GROUPS * group_size.count() as usize;
            if grouped < max { grouped } else { max }
        }
    };
    fragments * mtu_width as usize
}

/// Sender configuration. `flags` may contain only AUTH and ENCRYPTED;
/// ENCRYPTED requires AUTH.
#[derive(Clone, Copy, Debug)]
pub struct Config {
    pub session_id: u32,
    pub profile: u8,
    pub strip_count: u8,
    pub mtu_width: u16,
    pub flags: u8,
    pub use_lpt: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            session_id: 0,
            profile: 0,
            strip_count: 1,
            mtu_width: protocol::P2_DEFAULT_MTU_WIDTH,
            flags: 0,
            use_lpt: false,
        }
    }
}

fn valid_config(cfg: &Config) -> bool {
    cfg.strip_count > 0
        && cfg.strip_count <= protocol::P2_MAX_STRIPS
        && CodecProfile::from_u8(cfg.profile).is_some()
        && (protocol::P2_MIN_MTU_WIDTH..=protocol::P2_MAX_MTU_WIDTH).contains(&cfg.mtu_width)
        && (cfg.flags & !(protocol::flags::AUTH | protocol::flags::ENCRYPTED)) == 0
        && ((cfg.flags & protocol::flags::ENCRYPTED) == 0
            || (cfg.flags & protocol::flags::AUTH) != 0)
}

fn valid_strip(cfg: &Config, strip: &Strip<'_>) -> bool {
    strip.strip_id < cfg.strip_count
        && wire::frag_count(
            u32::try_from(strip.data.len()).unwrap_or(u32::MAX),
            cfg.mtu_width,
        ) != 0
}

fn burst_parameters(
    fec: FecMode,
    fragments: u16,
) -> Result<Option<(protocol::BurstGroupSize, bool, u8)>> {
    match fec {
        FecMode::StripXor => Ok(None),
        FecMode::BurstXor {
            group_size,
            interleaved,
        } => {
            let groups = wire::burst_num_groups(fragments, group_size).ok_or(Status::Invalid)?;
            Ok(Some((group_size, interleaved, groups)))
        }
    }
}

/// Returns the exact transmit size of a strip, including its repair packets.
/// `ip_udp_bytes` is the external datagram overhead, typically 28 for IPv4 or
/// 48 for IPv6 without extension headers.
///
/// # Errors
/// Returns [`Status::Invalid`] for an invalid strip, configuration, or size.
pub fn strip_wire_bytes(
    cfg: &Config,
    strip_size: usize,
    fec: FecMode,
    ip_udp_bytes: usize,
) -> Result<usize> {
    if !valid_config(cfg) || strip_size > max_strip_bytes(cfg.mtu_width, fec) {
        return Err(Status::Invalid.into());
    }
    let fragments = wire::frag_count(strip_size as u32, cfg.mtu_width);
    if fragments == 0 {
        return Err(Status::Invalid.into());
    }
    let repairs = burst_parameters(fec, fragments)?.map_or(1, |(_, _, groups)| usize::from(groups));
    let packet_overhead = wire::HEADER_SIZE
        + if cfg.flags & protocol::flags::AUTH != 0 {
            wire::TAG_SIZE
        } else {
            0
        };
    let overhead = ip_udp_bytes
        .checked_add(packet_overhead)
        .ok_or(Status::Invalid)?;
    (usize::from(fragments) + repairs)
        .checked_mul(overhead)
        .and_then(|bytes| {
            bytes.checked_add(strip_size + repairs * usize::from(cfg.mtu_width).min(strip_size))
        })
        .ok_or_else(|| Status::Invalid.into())
}

/// Send all fragments of one strip plus its XOR parity, in order.
///
/// # Errors
/// [`Status::Invalid`] for a bad configuration or strip; propagates
/// [`wire::seal_packet`] and emit failures.
pub fn send_strip(
    cfg: &Config,
    ks: Option<&mut MediaContext>,
    frame_id: u32,
    pts_90khz: u32,
    strip: &Strip<'_>,
    is_last_strip: bool,
    emit: &mut dyn FnMut(&[u8]) -> Result<()>,
) -> Result<()> {
    send_strip_with_fec(
        cfg,
        ks,
        frame_id,
        pts_90khz,
        strip,
        is_last_strip,
        FecMode::StripXor,
        emit,
    )
}

/// Send all fragments of one strip using the selected [`FecMode`].
///
/// # Errors
/// [`Status::Invalid`] for a bad configuration, strip, or burst group count
/// exceeding `P2_MAX_BURST_GROUPS`; [`Status::OutOfMemory`] if burst parity
/// scratch cannot be reserved; propagates [`wire::seal_packet`] and emit errors.
#[allow(clippy::too_many_arguments)]
pub fn send_strip_with_fec(
    cfg: &Config,
    ks: Option<&mut MediaContext>,
    frame_id: u32,
    pts_90khz: u32,
    strip: &Strip<'_>,
    is_last_strip: bool,
    fec: FecMode,
    emit: &mut dyn FnMut(&[u8]) -> Result<()>,
) -> Result<()> {
    send_strip_with_scratch(
        cfg,
        ks,
        frame_id,
        pts_90khz,
        strip,
        is_last_strip,
        fec,
        &mut Vec::new(),
        emit,
    )
}

/// Packetizes a strip using caller-owned, reusable burst parity storage.
///
/// # Errors
/// Returns the same errors as [`send_strip_with_fec`].
#[allow(clippy::too_many_arguments)]
pub fn send_strip_with_scratch(
    cfg: &Config,
    mut ks: Option<&mut MediaContext>,
    frame_id: u32,
    pts_90khz: u32,
    strip: &Strip<'_>,
    is_last_strip: bool,
    fec: FecMode,
    burst_parities: &mut Vec<u8>,
    emit: &mut dyn FnMut(&[u8]) -> Result<()>,
) -> Result<()> {
    if !valid_config(cfg)
        || !valid_strip(cfg, strip)
        || strip.data.len() > max_strip_bytes(cfg.mtu_width, fec)
    {
        return Err(Status::Invalid.into());
    }
    let strip_size = u32::try_from(strip.data.len()).map_err(|_| Status::Invalid)?;
    let n = wire::frag_count(strip_size, cfg.mtu_width);
    if n == 0 {
        return Err(Status::Invalid.into());
    }
    let burst_cfg = burst_parameters(fec, n)?;

    let mut flags = cfg.flags;
    if strip.is_idr {
        flags |= protocol::flags::IDR;
    }
    if is_last_strip {
        flags |= protocol::flags::LAST_STRIP;
    }

    let mut pkt = [0u8; MAX_PACKET];
    let parity_len = usize::from(cfg.mtu_width).min(strip.data.len());
    let mut strip_parity = [0u8; MAX_MTU_WIDTH];
    burst_parities.clear();
    if let Some((_, _, num_groups)) = burst_cfg {
        let total = usize::from(num_groups)
            .checked_mul(parity_len)
            .ok_or(Status::OutOfMemory)?;
        burst_parities
            .try_reserve_exact(total)
            .map_err(|_| Status::OutOfMemory)?;
        burst_parities.resize(total, 0);
    }

    for i in 0..n {
        let off = u32::from(i) * u32::from(cfg.mtu_width);
        let rem = strip_size - off;
        let pay_len = usize::from(cfg.mtu_width).min(rem as usize);
        let src = &strip.data[off as usize..][..pay_len];

        if let Some((group_size, interleaved, num_groups)) = burst_cfg {
            let g = usize::from(wire::burst_group_for_frag(
                i,
                num_groups,
                group_size,
                interleaved,
            ));
            xor_into(&mut burst_parities[g * parity_len..][..parity_len], src);
        } else {
            xor_into(&mut strip_parity[..parity_len], src);
        }

        let hdr = wire::Header {
            msg_type: MsgType::DATA.0,
            flags,
            codec_profile: cfg.profile,
            key_epoch: ks.as_ref().map_or(0, |k| k.current_epoch()),
            session_id: cfg.session_id,
            frame_id,
            pts_90khz,
            strip_id: strip.strip_id,
            frag_idx: i,
            mtu_width: cfg.mtu_width,
            strip_size,
        };
        let pkt_len = wire::seal_packet(&hdr, ks.as_deref_mut(), 0, src, &mut pkt)?;
        emit(&pkt[..pkt_len])?;
    }

    if let Some((group_size, interleaved, num_groups)) = burst_cfg {
        for g in 0..num_groups {
            let frag_idx = wire::encode_burst_frag_idx(wire::BurstParitySpec {
                group_size,
                interleaved,
                group_idx: g,
            })
            .ok_or(Status::Invalid)?;
            let phdr = wire::Header {
                msg_type: MsgType::BURST_PARITY.0,
                flags,
                codec_profile: cfg.profile,
                key_epoch: ks.as_ref().map_or(0, |k| k.current_epoch()),
                session_id: cfg.session_id,
                frame_id,
                pts_90khz,
                strip_id: strip.strip_id,
                frag_idx,
                mtu_width: cfg.mtu_width,
                strip_size,
            };
            let psrc = &burst_parities[usize::from(g) * parity_len..][..parity_len];
            let pkt_len = wire::seal_packet(&phdr, ks.as_deref_mut(), 0, psrc, &mut pkt)?;
            emit(&pkt[..pkt_len])?;
        }
        Ok(())
    } else {
        let phdr = wire::Header {
            msg_type: MsgType::PARITY.0,
            flags,
            codec_profile: cfg.profile,
            key_epoch: ks.as_ref().map_or(0, |k| k.current_epoch()),
            session_id: cfg.session_id,
            frame_id,
            pts_90khz,
            strip_id: strip.strip_id,
            frag_idx: n,
            mtu_width: cfg.mtu_width,
            strip_size,
        };
        let pkt_len = wire::seal_packet(&phdr, ks, 0, &strip_parity[..parity_len], &mut pkt)?;
        emit(&pkt[..pkt_len])
    }
}

/// Send a whole frame: strip 0 first, the rest in LPT order when enabled,
/// each strip followed immediately by its parity. `strips.len()` must equal
/// the configured strip count and every strip id must appear once.
///
/// # Errors
/// [`Status::Invalid`] for a bad frame; propagates emit failures.
pub fn send_frame(
    cfg: &Config,
    ks: Option<&mut MediaContext>,
    frame_id: u32,
    pts_90khz: u32,
    strips: &[Strip<'_>],
    emit: &mut dyn FnMut(&[u8]) -> Result<()>,
) -> Result<()> {
    send_frame_with_fec(
        cfg,
        ks,
        frame_id,
        pts_90khz,
        strips,
        FecMode::StripXor,
        emit,
    )
}

/// Send a whole frame using the selected [`FecMode`].
///
/// # Errors
/// [`Status::Invalid`] for a bad frame; propagates [`send_strip_with_fec`] errors.
pub fn send_frame_with_fec(
    cfg: &Config,
    mut ks: Option<&mut MediaContext>,
    frame_id: u32,
    pts_90khz: u32,
    strips: &[Strip<'_>],
    fec: FecMode,
    emit: &mut dyn FnMut(&[u8]) -> Result<()>,
) -> Result<()> {
    if !valid_config(cfg) || strips.len() != usize::from(cfg.strip_count) {
        return Err(Status::Invalid.into());
    }
    let mut seen: u32 = 0;
    for s in strips {
        if !valid_strip(cfg, s) || s.data.len() > max_strip_bytes(cfg.mtu_width, fec) {
            return Err(Status::Invalid.into());
        }
        let bit = 1u32 << s.strip_id;
        if seen & bit != 0 {
            return Err(Status::Invalid.into());
        }
        seen |= bit;
    }

    let count = strips.len();
    let mut order = [0usize; protocol::P2_MAX_STRIPS as usize];
    for (i, slot) in order[..count].iter_mut().enumerate() {
        *slot = i;
    }
    let top_pos = strips.iter().position(|s| s.strip_id == 0);
    if let Some(top) = top_pos
        && top != 0
    {
        order.swap(0, top);
    }

    let start = usize::from(top_pos.is_some());
    if cfg.use_lpt && count > start + 1 {
        order[start..count].sort_by(|&a, &b| strips[b].est_decode_us.cmp(&strips[a].est_decode_us));
    }

    let mut parity_scratch = Vec::new();
    for (i, &idx) in order[..count].iter().enumerate() {
        let is_last = i + 1 == count;
        send_strip_with_scratch(
            cfg,
            ks.as_deref_mut(),
            frame_id,
            pts_90khz,
            &strips[idx],
            is_last,
            fec,
            &mut parity_scratch,
            emit,
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn wire_budget_matches_emitted_datagrams_with_short_tail() {
        let cfg = Config::default();
        let payload = vec![0x5a; 9 * usize::from(cfg.mtu_width) + 23];
        let strip = Strip {
            strip_id: 0,
            data: &payload,
            is_idr: true,
            est_decode_us: 0,
        };
        let burst = FecMode::BurstXor {
            group_size: protocol::BurstGroupSize::G8,
            interleaved: true,
        };
        for (fec, packets, repairs) in [(FecMode::StripXor, 11, 1), (burst, 12, 2)] {
            let estimate = strip_wire_bytes(&cfg, payload.len(), fec, 28).unwrap();
            assert_eq!(
                payload.len() + repairs * usize::from(cfg.mtu_width) + packets * 52,
                estimate
            );
            let mut emitted = 0;
            send_strip_with_fec(&cfg, None, 0, 0, &strip, true, fec, &mut |datagram| {
                emitted += datagram.len() + 28;
                Ok(())
            })
            .unwrap();
            assert_eq!(estimate, emitted);
        }
    }

    #[test]
    fn negotiated_g8_access_unit_fragment_limit() {
        let fec = FecMode::BurstXor {
            group_size: protocol::BurstGroupSize::G8,
            interleaved: true,
        };
        assert_eq!(2_835_600, max_strip_bytes(1390, fec));
        assert_eq!(2_366_400, max_strip_bytes(1160, fec));
        assert_eq!(2_843_940, max_strip_bytes(1390, FecMode::StripXor));
    }

    use super::*;
    use crate::media::keys::MediaContext;
    use prism_crypto::AeadAlg;

    pub(super) fn init_test_keys(sid: u32) -> MediaContext {
        let mut master = [0u8; 32];
        let mut salt = [0u8; 32];
        for i in 0..32 {
            master[i] = (i + 1) as u8;
            salt[i] = (0xA0 + i) as u8;
        }
        MediaContext::new(&master, &salt, sid, AeadAlg::Aes128Gcm, 0, 0).unwrap()
    }

    #[derive(Default)]
    struct Capture {
        count: usize,
        parity_ids: Vec<u8>,
        data_ids: Vec<u8>,
    }

    impl Capture {
        fn emit(&mut self, pkt: &[u8]) -> Result<()> {
            self.count += 1;
            let hdr = wire::header_decode(pkt)?;
            if hdr.msg_type == MsgType::PARITY.0 {
                self.parity_ids.push(hdr.strip_id);
            } else if hdr.msg_type == MsgType::DATA.0 {
                self.data_ids.push(hdr.strip_id);
            }
            Ok(())
        }
    }

    #[test]
    fn lpt_orders_strip_0_first_then_descending_decode_time() {
        let mut ks = init_test_keys(99);
        let buf = [0u8; 300];
        let strips = [
            Strip {
                strip_id: 0,
                data: &buf,
                is_idr: false,
                est_decode_us: 10,
            },
            Strip {
                strip_id: 1,
                data: &buf,
                is_idr: false,
                est_decode_us: 200,
            },
            Strip {
                strip_id: 2,
                data: &buf,
                is_idr: false,
                est_decode_us: 900,
            },
            Strip {
                strip_id: 3,
                data: &buf,
                is_idr: false,
                est_decode_us: 500,
            },
        ];
        let cfg = Config {
            session_id: 99,
            profile: CodecProfile::Lossless as u8,
            strip_count: 4,
            mtu_width: 1390,
            flags: protocol::flags::AUTH | protocol::flags::ENCRYPTED,
            use_lpt: true,
        };
        let mut cap = Capture::default();
        send_frame(&cfg, Some(&mut ks), 0, 0, &strips, &mut |p| cap.emit(p)).unwrap();
        assert_eq!(4, cap.parity_ids.len());
        assert_eq!(0, cap.parity_ids[0]);
        assert_eq!(2, cap.parity_ids[1]);
        assert_eq!(3, cap.parity_ids[2]);
        assert_eq!(1, cap.parity_ids[3]);
    }

    #[test]
    fn fragmentation_and_parity_indices() {
        let mut ks = init_test_keys(3);
        let data = [0x5Au8; 300];
        let strip = Strip {
            strip_id: 1,
            data: &data,
            is_idr: true,
            est_decode_us: 0,
        };
        let cfg = Config {
            session_id: 3,
            mtu_width: 256,
            strip_count: 2,
            flags: protocol::flags::AUTH,
            profile: 0,
            use_lpt: false,
        };

        let mut idx = Vec::new();
        let mut types_seen = Vec::new();
        let mut last_flags = 0u8;
        send_strip(&cfg, Some(&mut ks), 1, 2, &strip, true, &mut |pkt| {
            let h = wire::header_decode(pkt)?;
            idx.push(h.frag_idx);
            types_seen.push(h.msg_type);
            last_flags = h.flags;
            Ok(())
        })
        .unwrap();
        assert_eq!(3, idx.len());
        assert_eq!(0, idx[0]);
        assert_eq!(1, idx[1]);
        assert_eq!(2, idx[2]);
        assert_eq!(MsgType::PARITY.0, types_seen[2]);
        assert_ne!(0, last_flags & protocol::flags::IDR);
        assert_ne!(0, last_flags & protocol::flags::LAST_STRIP);
    }

    #[test]
    fn frame_validation_happens_before_any_emit() {
        let data = [0u8; 10];
        let mut strips = [
            Strip {
                strip_id: 0,
                data: &data,
                is_idr: false,
                est_decode_us: 0,
            },
            Strip {
                strip_id: 1,
                data: &[],
                is_idr: false,
                est_decode_us: 0,
            },
        ];
        let cfg = Config {
            session_id: 7,
            profile: 0,
            strip_count: 2,
            mtu_width: 256,
            flags: 0,
            use_lpt: false,
        };
        let mut cap = Capture::default();
        assert_eq!(
            Err(Status::Invalid.into()),
            send_frame(&cfg, None, 0, 0, &strips, &mut |p| cap.emit(p))
        );
        assert_eq!(0, cap.count);

        strips[1] = Strip {
            strip_id: 0,
            data: &data,
            is_idr: false,
            est_decode_us: 0,
        };
        assert_eq!(
            Err(Status::Invalid.into()),
            send_frame(&cfg, None, 0, 0, &strips, &mut |p| cap.emit(p))
        );
        assert_eq!(0, cap.count);
    }

    #[test]
    fn invalid_configuration_and_strip_count_mismatch() {
        let data = [0u8; 10];
        let strips = [Strip {
            strip_id: 0,
            data: &data,
            is_idr: false,
            est_decode_us: 0,
        }];
        let mut cap = Capture::default();
        let cfg = Config {
            mtu_width: 255,
            ..Config::default()
        };
        assert_eq!(
            Err(Status::Invalid.into()),
            send_frame(&cfg, None, 0, 0, &strips, &mut |p| cap.emit(p))
        );
        let cfg = Config {
            flags: protocol::flags::ENCRYPTED,
            ..Config::default()
        };
        assert_eq!(
            Err(Status::Invalid.into()),
            send_frame(&cfg, None, 0, 0, &strips, &mut |p| cap.emit(p))
        );
        let cfg = Config {
            strip_count: 2,
            ..Config::default()
        };
        assert_eq!(
            Err(Status::Invalid.into()),
            send_frame(&cfg, None, 0, 0, &strips, &mut |p| cap.emit(p))
        );
        let bad = [Strip {
            strip_id: 1,
            data: &data,
            is_idr: false,
            est_decode_us: 0,
        }];
        assert_eq!(
            Err(Status::Invalid.into()),
            send_frame(&Config::default(), None, 0, 0, &bad, &mut |p| cap.emit(p))
        );
        assert_eq!(0, cap.count);
    }

    #[test]
    fn emit_failure_aborts_the_frame() {
        let mut calls = 0usize;
        let data = [0u8; 10];
        let strips = [Strip {
            strip_id: 0,
            data: &data,
            is_idr: false,
            est_decode_us: 0,
        }];
        assert_eq!(
            Err(Status::Io.into()),
            send_frame(&Config::default(), None, 0, 0, &strips, &mut |_| {
                calls += 1;
                Err(Status::Io.into())
            })
        );
        assert_eq!(1, calls);
    }

    #[test]
    fn no_lpt_keeps_strip_order_after_strip_0() {
        let buf = [0u8; 8];
        let strips = [
            Strip {
                strip_id: 2,
                data: &buf,
                is_idr: false,
                est_decode_us: 1,
            },
            Strip {
                strip_id: 0,
                data: &buf,
                is_idr: false,
                est_decode_us: 5,
            },
            Strip {
                strip_id: 1,
                data: &buf,
                is_idr: false,
                est_decode_us: 9,
            },
        ];
        let cfg = Config {
            strip_count: 3,
            use_lpt: false,
            ..Config::default()
        };
        let mut cap = Capture::default();
        send_frame(&cfg, None, 1, 0, &strips, &mut |p| cap.emit(p)).unwrap();
        assert_eq!(0, cap.parity_ids[0]);
        assert_eq!(2, cap.parity_ids[1]);
        assert_eq!(1, cap.parity_ids[2]);
    }
}
