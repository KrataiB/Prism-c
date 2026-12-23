//! Negotiation payload (specification section 8.7): TLV encode, strict decode
//! and the offer/answer rules.

use prism_core::Status;
use prism_core::bytes::{read_be16, read_be32, write_be16, write_be32};
use prism_core::protocol::{self, GeometryId, PixelFormat, Role, TlvType};

/// Negotiated session parameters; mirrors the TLV set of section 8.7.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Params {
    pub version: u16,
    pub role: Role,
    pub codec_profiles: u16,
    pub width: u16,
    pub height: u16,
    pub fps_num: u16,
    pub fps_den: u16,
    pub pixfmt: PixelFormat,
    pub strip_count: u8,
    pub geometry_id: GeometryId,
    pub mtu_width: u16,
    pub pacing_open_mbps: u16,
    pub pacing_steady_mbps: u16,
    pub flags: u8,
    pub capabilities: u32,
}

/// Largest encoded TLV sequence (all fields plus two padding TLVs).
pub const MAX_ENCODED: usize = 256;

fn put_tlv(out: &mut [u8], pos: &mut usize, tlv_type: TlvType, val: &[u8]) -> Result<(), Status> {
    if pos
        .checked_add(2)
        .and_then(|n| n.checked_add(val.len()))
        .is_none_or(|end| end > out.len())
    {
        return Err(Status::BufferTooSmall);
    }
    out[*pos] = tlv_type as u8;
    out[*pos + 1] = val.len() as u8;
    out[*pos + 2..][..val.len()].copy_from_slice(val);
    *pos += 2 + val.len();
    Ok(())
}

/// Encodes `p` followed by `padding_bytes` of zero PADDING TLVs (chunked to
/// 255-byte values).
///
/// # Errors
/// [`Status::BufferTooSmall`] when `out` cannot hold the encoding.
pub fn encode(p: &Params, padding_bytes: usize, out: &mut [u8]) -> Result<usize, Status> {
    let mut pos = 0usize;
    let mut buf = [0u8; 16];

    write_be16((&mut buf[0..2]).try_into().unwrap(), p.version);
    put_tlv(out, &mut pos, TlvType::Version, &buf[0..2])?;
    buf[0] = p.role as u8;
    put_tlv(out, &mut pos, TlvType::Role, &buf[0..1])?;
    write_be16((&mut buf[0..2]).try_into().unwrap(), p.codec_profiles);
    put_tlv(out, &mut pos, TlvType::CodecProfiles, &buf[0..2])?;
    write_be16((&mut buf[0..2]).try_into().unwrap(), p.width);
    write_be16((&mut buf[2..4]).try_into().unwrap(), p.height);
    write_be16((&mut buf[4..6]).try_into().unwrap(), p.fps_num);
    write_be16((&mut buf[6..8]).try_into().unwrap(), p.fps_den);
    buf[8] = p.pixfmt as u8;
    put_tlv(out, &mut pos, TlvType::VideoFormat, &buf[0..9])?;
    buf[0] = p.strip_count;
    buf[1] = p.geometry_id as u8;
    put_tlv(out, &mut pos, TlvType::Strips, &buf[0..2])?;
    write_be16((&mut buf[0..2]).try_into().unwrap(), p.mtu_width);
    put_tlv(out, &mut pos, TlvType::MtuWidth, &buf[0..2])?;
    write_be16((&mut buf[0..2]).try_into().unwrap(), p.pacing_open_mbps);
    write_be16((&mut buf[2..4]).try_into().unwrap(), p.pacing_steady_mbps);
    put_tlv(out, &mut pos, TlvType::Pacing, &buf[0..4])?;
    buf[0] = p.flags;
    put_tlv(out, &mut pos, TlvType::Flags, &buf[0..1])?;
    write_be32((&mut buf[0..4]).try_into().unwrap(), p.capabilities);
    put_tlv(out, &mut pos, TlvType::Capabilities, &buf[0..4])?;

    let mut remaining = padding_bytes;
    while remaining > 0 {
        let chunk = remaining.min(255);
        if pos + 2 + chunk > out.len() {
            return Err(Status::BufferTooSmall);
        }
        out[pos] = TlvType::Padding as u8;
        out[pos + 1] = chunk as u8;
        out[pos + 2..][..chunk].fill(0);
        pos += 2 + chunk;
        remaining -= chunk;
    }
    Ok(pos)
}

const REQUIRED_MASK: u32 = (1 << TlvType::Version as u32)
    | (1 << TlvType::Role as u32)
    | (1 << TlvType::CodecProfiles as u32)
    | (1 << TlvType::VideoFormat as u32)
    | (1 << TlvType::Strips as u32)
    | (1 << TlvType::MtuWidth as u32);

/// Decodes a TLV sequence into `Params`, validating every known field.
///
/// # Errors
/// [`Status::P3Negotiation`] for malformed/duplicate/missing TLVs or invalid
/// field values; [`Status::P3Version`] for a wrong protocol version.
pub fn decode(input: &[u8]) -> Result<Params, Status> {
    if input.len() < 2 {
        return Err(Status::P3Negotiation);
    }
    let mut out = Params::default();
    let mut pos = 0usize;
    let mut first = true;
    let mut present_mask: u32 = 0;

    while pos < input.len() {
        if pos + 2 > input.len() {
            return Err(Status::P3Negotiation);
        }
        let raw_type = input[pos];
        let len = usize::from(input[pos + 1]);
        pos += 2;
        if pos + len > input.len() {
            return Err(Status::P3Negotiation);
        }
        let val = &input[pos..][..len];
        pos += len;

        if first {
            first = false;
            if raw_type != TlvType::Version as u8 || len != 2 {
                return Err(Status::P3Negotiation);
            }
            out.version = read_be16(val.first_chunk::<2>().unwrap());
            if out.version != protocol::P3_VERSION {
                return Err(Status::P3Version);
            }
            present_mask |= 1 << TlvType::Version as u32;
            continue;
        }

        let Some(tlv_type) = TlvType::from_u8(raw_type) else {
            continue; // unknown type: skip by declared length
        };
        if tlv_type == TlvType::Padding {
            continue;
        }

        let bit = 1u32 << raw_type;
        if present_mask & bit != 0 {
            return Err(Status::P3Negotiation);
        }
        present_mask |= bit;

        match tlv_type {
            TlvType::Version | TlvType::Padding => unreachable!("handled above"),
            TlvType::Role => {
                if len != 1 {
                    return Err(Status::P3Negotiation);
                }
                out.role = Role::from_u8(val[0]).ok_or(Status::P3Negotiation)?;
            }
            TlvType::CodecProfiles => {
                if len != 2 {
                    return Err(Status::P3Negotiation);
                }
                out.codec_profiles = read_be16(val.first_chunk::<2>().unwrap());
            }
            TlvType::VideoFormat => {
                if len != 9 {
                    return Err(Status::P3Negotiation);
                }
                out.width = read_be16(&[val[0], val[1]]);
                out.height = read_be16(&[val[2], val[3]]);
                out.fps_num = read_be16(&[val[4], val[5]]);
                out.fps_den = read_be16(&[val[6], val[7]]);
                out.pixfmt = PixelFormat::from_u8(val[8]).ok_or(Status::P3Negotiation)?;
                if out.fps_den == 0 {
                    return Err(Status::P3Negotiation);
                }
            }
            TlvType::Strips => {
                if len != 2 || val[0] == 0 || val[0] > protocol::P2_MAX_STRIPS {
                    return Err(Status::P3Negotiation);
                }
                out.strip_count = val[0];
                out.geometry_id = GeometryId::from_u8(val[1]).ok_or(Status::P3Negotiation)?;
            }
            TlvType::MtuWidth => {
                if len != 2 {
                    return Err(Status::P3Negotiation);
                }
                out.mtu_width = read_be16(val.first_chunk::<2>().unwrap());
                if !(protocol::P2_MIN_MTU_WIDTH..=protocol::P2_MAX_MTU_WIDTH)
                    .contains(&out.mtu_width)
                {
                    return Err(Status::P3Negotiation);
                }
            }
            TlvType::Pacing => {
                if len != 4 {
                    return Err(Status::P3Negotiation);
                }
                out.pacing_open_mbps = read_be16(&[val[0], val[1]]);
                out.pacing_steady_mbps = read_be16(&[val[2], val[3]]);
            }
            TlvType::Flags => {
                if len != 1 {
                    return Err(Status::P3Negotiation);
                }
                out.flags = val[0];
            }
            TlvType::Capabilities => {
                if len != 4 {
                    return Err(Status::P3Negotiation);
                }
                out.capabilities = read_be32(val.first_chunk::<4>().unwrap());
            }
        }
    }

    if present_mask & REQUIRED_MASK != REQUIRED_MASK {
        return Err(Status::P3Negotiation);
    }
    Ok(out)
}

/// Validates structural invariants on a parameter set constructed directly.
const fn params_valid(p: &Params) -> bool {
    p.fps_den != 0
        && p.strip_count > 0
        && p.strip_count <= protocol::P2_MAX_STRIPS
        && p.mtu_width >= protocol::P2_MIN_MTU_WIDTH
        && p.mtu_width <= protocol::P2_MAX_MTU_WIDTH
}

/// Applies the section 8.7 rules to an initiator offer and the responder's
/// local parameters. `expect_psk` is true for `IKpsk2` suites.
///
/// # Errors
/// [`Status::P3Version`] for a wrong version, [`Status::P3Negotiation`] when
/// parameters are invalid, have nothing in common, or a PSK is expected but unused.
pub fn negotiate(
    init_offer: &Params,
    resp_local: &Params,
    expect_psk: bool,
) -> Result<Params, Status> {
    if init_offer.version != protocol::P3_VERSION || resp_local.version != protocol::P3_VERSION {
        return Err(Status::P3Version);
    }
    if !params_valid(init_offer) || !params_valid(resp_local) {
        return Err(Status::P3Negotiation);
    }
    let role_ok = matches!(
        (init_offer.role, resp_local.role),
        (Role::Source, Role::Sink)
            | (Role::Sink, Role::Source)
            | (Role::Bidirectional, _)
            | (_, Role::Bidirectional)
    );
    if !role_ok {
        return Err(Status::P3Negotiation);
    }
    let mut common_profiles = init_offer.codec_profiles & resp_local.codec_profiles;
    if resp_local.width == 0 || resp_local.height == 0 {
        return Err(Status::P3Negotiation);
    }
    let sink_wildcard =
        init_offer.role == Role::Sink && init_offer.width == 0 && init_offer.height == 0;
    let (width, height, fps_num, fps_den, pixfmt, strip_count, geometry_id) = if sink_wildcard {
        (
            resp_local.width,
            resp_local.height,
            resp_local.fps_num,
            resp_local.fps_den,
            resp_local.pixfmt,
            resp_local.strip_count,
            resp_local.geometry_id,
        )
    } else {
        if init_offer.width != resp_local.width
            || init_offer.height != resp_local.height
            || init_offer.fps_num != resp_local.fps_num
            || init_offer.fps_den != resp_local.fps_den
            || init_offer.pixfmt != resp_local.pixfmt
            || init_offer.strip_count != resp_local.strip_count
            || init_offer.geometry_id != resp_local.geometry_id
        {
            return Err(Status::P3Negotiation);
        }
        (
            init_offer.width,
            init_offer.height,
            init_offer.fps_num,
            init_offer.fps_den,
            init_offer.pixfmt,
            init_offer.strip_count,
            init_offer.geometry_id,
        )
    };
    if pixfmt == PixelFormat::Nv12
        && (width != 1920
            || height != 1080
            || strip_count != 9
            || geometry_id != GeometryId::EvenRowBoundaries)
    {
        common_profiles &= !(1 << protocol::CodecProfile::Lossless as u8);
    }
    if common_profiles == 0 {
        return Err(Status::P3Negotiation);
    }
    let common_caps = init_offer.capabilities & resp_local.capabilities;
    if strip_count > 16 && common_caps & protocol::capability::FEEDBACK_EXT == 0 {
        return Err(Status::P3Negotiation);
    }
    let init_psk = init_offer.flags & protocol::neg_flag::PSK_USED != 0;
    if expect_psk && !init_psk {
        return Err(Status::P3Negotiation);
    }

    let flags_or = init_offer.flags | resp_local.flags;
    let flags_and = init_offer.flags & resp_local.flags;
    Ok(Params {
        version: protocol::P3_VERSION,
        role: resp_local.role,
        codec_profiles: common_profiles,
        width,
        height,
        fps_num,
        fps_den,
        pixfmt,
        strip_count,
        geometry_id,
        mtu_width: init_offer.mtu_width.min(resp_local.mtu_width),
        pacing_open_mbps: resp_local.pacing_open_mbps.min(init_offer.pacing_open_mbps),
        pacing_steady_mbps: resp_local
            .pacing_steady_mbps
            .min(init_offer.pacing_steady_mbps),
        flags: (flags_or & protocol::neg_flag::REQUIRE_AUTH)
            | (flags_or & protocol::neg_flag::ENCRYPT)
            | (if expect_psk {
                protocol::neg_flag::PSK_USED
            } else {
                0
            })
            | (flags_and & protocol::neg_flag::AUDIO),
        capabilities: common_caps,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use prism_core::protocol::CodecProfile;

    #[test]
    fn literal_lossless_video_tuples_negotiate_without_conversion() {
        const NV12: &[u8] = b"\x01\x02\x03\x00\x02\x01\x00\x03\x02\x00\x08\x04\x09\x07\x80\x04\x38\x00\x3c\x00\x01\x02\x05\x02\x09\x00\x06\x02\x05\x6e";
        const PLANAR_422: &[u8] = b"\x01\x02\x03\x00\x02\x01\x00\x03\x02\x00\x08\x04\x09\x07\x80\x04\x38\x00\x3c\x00\x01\x00\x05\x02\x09\x01\x06\x02\x05\x6e";
        for (bytes, format, geometry) in [
            (NV12, PixelFormat::Nv12, GeometryId::EvenRowBoundaries),
            (PLANAR_422, PixelFormat::I422, GeometryId::ShortTail),
        ] {
            let source = decode(bytes).unwrap();
            let sink = Params {
                role: Role::Sink,
                ..source
            };
            let agreed = negotiate(&source, &sink, false).unwrap();
            assert_eq!(
                (0x0008, format, geometry, 9),
                (
                    agreed.codec_profiles,
                    agreed.pixfmt,
                    agreed.geometry_id,
                    agreed.strip_count,
                )
            );
            let mut encoded = [0; 64];
            assert!(encode(&source, 0, &mut encoded).unwrap() >= bytes.len());
            assert_eq!(bytes, &encoded[..bytes.len()]);
        }
        let mut nv12_sink = Params {
            role: Role::Sink,
            ..decode(NV12).unwrap()
        };
        let planar_source = decode(PLANAR_422).unwrap();
        assert_eq!(
            Err(Status::P3Negotiation),
            negotiate(&planar_source, &nv12_sink, false)
        );
        nv12_sink.geometry_id = GeometryId::ShortTail;
        assert_eq!(
            Err(Status::P3Negotiation),
            negotiate(
                &Params {
                    role: Role::Source,
                    ..nv12_sink
                },
                &nv12_sink,
                false
            )
        );
    }

    fn test_offer(role: Role, psk: bool) -> Params {
        Params {
            version: protocol::P3_VERSION,
            role,
            codec_profiles: (1 << CodecProfile::Avc422 as u8) | (1 << CodecProfile::Lossless as u8),
            width: 1920,
            height: 1080,
            fps_num: 60,
            fps_den: 1,
            pixfmt: PixelFormat::I422,
            strip_count: 9,
            geometry_id: GeometryId::EvenRowBoundaries,
            mtu_width: protocol::P2_DEFAULT_MTU_WIDTH,
            pacing_open_mbps: 350,
            pacing_steady_mbps: 250,
            flags: protocol::neg_flag::REQUIRE_AUTH
                | protocol::neg_flag::ENCRYPT
                | (if psk { protocol::neg_flag::PSK_USED } else { 0 }),
            capabilities: protocol::capability::FEEDBACK_EXT
                | protocol::capability::COOKIE_SUPPORTED,
        }
    }

    #[test]
    fn tlv_round_trip_and_unknown_type_skip() {
        let p = test_offer(Role::Source, false);
        let mut buf = [0u8; MAX_ENCODED];
        let len = encode(&p, 10, &mut buf).unwrap();
        buf[len] = 0x55;
        buf[len + 1] = 3;
        buf[len + 2] = 1;
        buf[len + 3] = 2;
        buf[len + 4] = 3;
        let dec = decode(&buf[..len + 5]).unwrap();
        assert_eq!(protocol::P3_VERSION, dec.version);
        assert_eq!(1390, dec.mtu_width);
        assert_eq!(p.strip_count, dec.strip_count);
        assert_eq!(p.capabilities, dec.capabilities);
    }

    #[test]
    fn tlv_duplicate_rejected() {
        let p = test_offer(Role::Source, false);
        let mut buf = [0u8; MAX_ENCODED];
        let len = encode(&p, 0, &mut buf).unwrap();
        buf[len] = TlvType::Role as u8;
        buf[len + 1] = 1;
        buf[len + 2] = Role::Sink as u8;
        assert_eq!(Err(Status::P3Negotiation), decode(&buf[..len + 3]));
    }

    #[test]
    fn tlv_wrong_version_and_truncation() {
        let p = test_offer(Role::Source, false);
        let mut buf = [0u8; MAX_ENCODED];
        encode(&p, 0, &mut buf).unwrap();
        write_be16((&mut buf[2..4]).try_into().unwrap(), 0x0200);
        assert_eq!(Err(Status::P3Version), decode(&buf[..4]));
        let mut padded = [0u8; MAX_ENCODED];
        let padded_len = encode(&p, 4, &mut padded).unwrap();
        assert_eq!(
            Err(Status::P3Negotiation),
            decode(&padded[..padded_len - 1])
        );
        assert_eq!(Err(Status::P3Negotiation), decode(&[]));
        assert_eq!(Err(Status::P3Negotiation), decode(&[0x02, 0x01, 0x00]));
    }

    #[test]
    fn tlv_field_validation_including_geometry_id() {
        let p = test_offer(Role::Source, false);
        let mut buf = [0u8; MAX_ENCODED];
        let len = encode(&p, 0, &mut buf).unwrap();

        let mut tampered = buf;
        tampered[16 + 2 + 2 + 2 + 6] = 0;
        assert_eq!(Err(Status::P3Negotiation), decode(&tampered[..len]));

        let mut mtu = buf;
        let mut pos = 0usize;
        while pos < len {
            if mtu[pos] == TlvType::MtuWidth as u8 {
                write_be16((&mut mtu[pos + 2..][..2]).try_into().unwrap(), 255);
                break;
            }
            pos += 2 + usize::from(mtu[pos + 1]);
        }
        assert_eq!(Err(Status::P3Negotiation), decode(&mtu[..len]));

        let mut role = buf;
        pos = 0;
        while pos < len {
            if role[pos] == TlvType::Role as u8 {
                role[pos + 2] = 3;
                break;
            }
            pos += 2 + usize::from(role[pos + 1]);
        }
        assert_eq!(Err(Status::P3Negotiation), decode(&role[..len]));

        let mut bad_geom = buf;
        pos = 0;
        while pos < len {
            if bad_geom[pos] == TlvType::Strips as u8 {
                bad_geom[pos + 3] = 2;
                break;
            }
            pos += 2 + usize::from(bad_geom[pos + 1]);
        }
        assert_eq!(Err(Status::P3Negotiation), decode(&bad_geom[..len]));
    }

    #[test]
    fn encode_rejects_a_small_output() {
        let p = test_offer(Role::Source, false);
        let mut small = [0u8; 8];
        assert_eq!(Err(Status::BufferTooSmall), encode(&p, 0, &mut small));
    }

    #[test]
    fn negotiate_applies_intersection_and_minima() {
        let offer = test_offer(Role::Source, false);
        let mut local = test_offer(Role::Sink, false);
        local.codec_profiles = 1 << CodecProfile::Avc422 as u8;
        local.mtu_width = 1000;
        local.pacing_open_mbps = 100;
        let agreed = negotiate(&offer, &local, false).unwrap();
        assert_eq!(Role::Sink, agreed.role);
        assert_eq!(1000, agreed.mtu_width);
        assert_eq!(100, agreed.pacing_open_mbps);
        assert_eq!(250, agreed.pacing_steady_mbps);
        let mut no_common = local;
        no_common.codec_profiles = 1 << CodecProfile::Hevc422 as u8;
        assert_eq!(
            Err(Status::P3Negotiation),
            negotiate(&offer, &no_common, false)
        );
    }

    #[test]
    fn negotiate_enforces_psk_version_and_format_equality() {
        let offer = test_offer(Role::Source, true);
        let mut local = test_offer(Role::Sink, true);
        let agreed = negotiate(&offer, &local, true).unwrap();
        assert_ne!(0, agreed.flags & protocol::neg_flag::PSK_USED);

        local.flags &= !protocol::neg_flag::PSK_USED;
        let agreed_no_psk_flag = negotiate(&offer, &local, false).unwrap();
        assert_eq!(0, agreed_no_psk_flag.flags & protocol::neg_flag::PSK_USED);

        local.width = 1280;
        assert_eq!(Err(Status::P3Negotiation), negotiate(&offer, &local, false));
        local.width = offer.width;
        local.version = 0x0200;
        assert_eq!(Err(Status::P3Version), negotiate(&offer, &local, false));
        local.version = protocol::P3_VERSION;

        let plain = test_offer(Role::Source, false);
        assert_eq!(Err(Status::P3Negotiation), negotiate(&plain, &local, true));

        let mut many = test_offer(Role::Source, false);
        many.strip_count = 17;
        let mut many_local = test_offer(Role::Sink, false);
        many_local.strip_count = 17;
        many.capabilities = 0;
        many_local.capabilities = 0;
        assert_eq!(
            Err(Status::P3Negotiation),
            negotiate(&many, &many_local, false)
        );
        many_local.capabilities = protocol::capability::FEEDBACK_EXT;
        assert_eq!(
            Err(Status::P3Negotiation),
            negotiate(&many, &many_local, false)
        );
        many.capabilities = protocol::capability::FEEDBACK_EXT;
        negotiate(&many, &many_local, false).unwrap();
    }

    #[test]
    fn negotiate_rejects_same_role_and_supports_sink_wildcard() {
        let src_a = test_offer(Role::Source, false);
        let src_b = test_offer(Role::Source, false);
        assert_eq!(Err(Status::P3Negotiation), negotiate(&src_a, &src_b, false));
        let sink_a = test_offer(Role::Sink, false);
        let sink_b = test_offer(Role::Sink, false);
        assert_eq!(
            Err(Status::P3Negotiation),
            negotiate(&sink_a, &sink_b, false)
        );

        let mut wildcard_sink = test_offer(Role::Sink, false);
        wildcard_sink.width = 0;
        wildcard_sink.height = 0;
        let mut source = test_offer(Role::Source, false);
        source.width = 1280;
        source.height = 720;
        source.fps_num = 30;
        source.strip_count = 1;
        source.pixfmt = PixelFormat::Nv12;
        let agreed = negotiate(&wildcard_sink, &source, false).unwrap();
        assert_eq!(Role::Source, agreed.role);
        assert_eq!(1280, agreed.width);
        assert_eq!(720, agreed.height);
        assert_eq!(30, agreed.fps_num);
        assert_eq!(1, agreed.strip_count);
        assert_eq!(PixelFormat::Nv12, agreed.pixfmt);
    }

    #[test]
    fn padding_is_ignored_and_multi_byte_padding_decodes() {
        let p = test_offer(Role::Source, false);
        let mut buf = [0u8; MAX_ENCODED + 260];
        let len = encode(&p, 260, &mut buf).unwrap();
        assert_eq!(0xFF, buf[len - 260 - 4]);
        assert_eq!(255, buf[len - 260 - 3]);
        assert_eq!(0xFF, buf[len - 7]);
        assert_eq!(5, buf[len - 6]);
        assert_eq!(0, buf[len - 1]);
        let dec = decode(&buf[..len]).unwrap();
        assert_eq!(p.width, dec.width);
    }
}
