//! Negotiation payload (specification section 8.7): TLV encode, strict decode
//! and the offer/answer rules.
//!
//! VERSION must be the first TLV. A decoder skips unknown types, rejects
//! duplicate known types, truncation and wrong lengths. Values are
//! caller-owned plain data; no function allocates or performs I/O.

const std = @import("std");
const bytes = @import("../bytes.zig");
const types = @import("../types.zig");
const protocol = @import("../protocol.zig");

pub const Status = types.Status;

/// Negotiated session parameters; mirrors the TLV set of section 8.7.
pub const Params = struct {
    version: u16 = 0,
    role: u8 = 0,
    codec_profiles: u16 = 0,
    width: u16 = 0,
    height: u16 = 0,
    fps_num: u16 = 0,
    fps_den: u16 = 0,
    pixfmt: u8 = 0,
    strip_count: u8 = 0,
    geometry_id: u8 = 0,
    mtu_width: u16 = 0,
    pacing_open_mbps: u16 = 0,
    pacing_steady_mbps: u16 = 0,
    flags: u8 = 0,
    capabilities: u32 = 0,
};

/// Largest encoded TLV sequence (all fields plus two padding TLVs).
pub const max_encoded = 256;

fn putTlv(out: []u8, pos: *usize, tlv_type: u8, val: []const u8) Status!void {
    if (pos.* + 2 + val.len > out.len) return error.BufferTooSmall;
    out[pos.*] = tlv_type;
    out[pos.* + 1] = @intCast(val.len);
    @memcpy(out[pos.* + 2 ..][0..val.len], val);
    pos.* += 2 + val.len;
}

/// Encodes `p` followed by `padding_bytes` of zero PADDING TLVs (chunked to
/// 255-byte values).
pub fn encode(p: *const Params, padding_bytes: usize, out: []u8) Status!usize {
    var pos: usize = 0;
    var buf: [16]u8 = undefined;

    bytes.writeBe16(buf[0..2], p.version);
    try putTlv(out, &pos, @backingInt(protocol.TlvType.version), buf[0..2]);
    buf[0] = p.role;
    try putTlv(out, &pos, @backingInt(protocol.TlvType.role), buf[0..1]);
    bytes.writeBe16(buf[0..2], p.codec_profiles);
    try putTlv(out, &pos, @backingInt(protocol.TlvType.codec_profiles), buf[0..2]);
    bytes.writeBe16(buf[0..2], p.width);
    bytes.writeBe16(buf[2..4], p.height);
    bytes.writeBe16(buf[4..6], p.fps_num);
    bytes.writeBe16(buf[6..8], p.fps_den);
    buf[8] = p.pixfmt;
    try putTlv(out, &pos, @backingInt(protocol.TlvType.video_format), buf[0..9]);
    buf[0] = p.strip_count;
    buf[1] = p.geometry_id;
    try putTlv(out, &pos, @backingInt(protocol.TlvType.strips), buf[0..2]);
    bytes.writeBe16(buf[0..2], p.mtu_width);
    try putTlv(out, &pos, @backingInt(protocol.TlvType.mtu_width), buf[0..2]);
    bytes.writeBe16(buf[0..2], p.pacing_open_mbps);
    bytes.writeBe16(buf[2..4], p.pacing_steady_mbps);
    try putTlv(out, &pos, @backingInt(protocol.TlvType.pacing), buf[0..4]);
    buf[0] = p.flags;
    try putTlv(out, &pos, @backingInt(protocol.TlvType.flags), buf[0..1]);
    bytes.writeBe32(buf[0..4], p.capabilities);
    try putTlv(out, &pos, @backingInt(protocol.TlvType.capabilities), buf[0..4]);

    var remaining = padding_bytes;
    while (remaining > 0) {
        const chunk: usize = @min(remaining, 255);
        try putTlv(out, &pos, @backingInt(protocol.TlvType.padding), out[0..0]);
        // putTlv wrote a zero-length padding; overwrite with the real length
        // and zero bytes.
        out[pos - 2] = @backingInt(protocol.TlvType.padding);
        out[pos - 1] = @intCast(chunk);
        if (pos + chunk > out.len) return error.BufferTooSmall;
        @memset(out[pos..][0..chunk], 0);
        pos += chunk;
        remaining -= chunk;
    }
    return pos;
}

const required_mask: u32 =
    (@as(u32, 1) << @backingInt(protocol.TlvType.version)) |
    (@as(u32, 1) << @backingInt(protocol.TlvType.role)) |
    (@as(u32, 1) << @backingInt(protocol.TlvType.codec_profiles)) |
    (@as(u32, 1) << @backingInt(protocol.TlvType.video_format)) |
    (@as(u32, 1) << @backingInt(protocol.TlvType.strips)) |
    (@as(u32, 1) << @backingInt(protocol.TlvType.mtu_width));

/// Decodes a TLV sequence into `out`, validating every known field.
pub fn decode(in: []const u8) Status!Params {
    if (in.len < 2) return error.P3_Negotiation;
    var out: Params = .{};
    var pos: usize = 0;
    var first = true;
    var present_mask: u32 = 0;

    while (pos < in.len) {
        if (pos + 2 > in.len) return error.P3_Negotiation;
        const tlv_type = in[pos];
        const len = in[pos + 1];
        pos += 2;
        if (pos + len > in.len) return error.P3_Negotiation;
        const val = in[pos..][0..len];
        pos += len;

        if (first) {
            first = false;
            if (tlv_type != @backingInt(protocol.TlvType.version) or len != 2) {
                return error.P3_Negotiation;
            }
            out.version = bytes.readBe16(val[0..2]);
            if (out.version != protocol.p3_version) return error.P3_Version;
            present_mask |= @as(u32, 1) << @backingInt(protocol.TlvType.version);
            continue;
        }

        if (tlv_type == @backingInt(protocol.TlvType.padding)) continue;

        if (tlv_type >= 0x01 and tlv_type <= 0x09) {
            const bit = @as(u32, 1) << @intCast(tlv_type);
            if (present_mask & bit != 0) return error.P3_Negotiation;
            present_mask |= bit;
        }

        switch (tlv_type) {
            @backingInt(protocol.TlvType.version) => return error.P3_Negotiation,
            @backingInt(protocol.TlvType.role) => {
                if (len != 1 or val[0] > @backingInt(protocol.Role.bidirectional)) {
                    return error.P3_Negotiation;
                }
                out.role = val[0];
            },
            @backingInt(protocol.TlvType.codec_profiles) => {
                if (len != 2) return error.P3_Negotiation;
                out.codec_profiles = bytes.readBe16(val[0..2]);
            },
            @backingInt(protocol.TlvType.video_format) => {
                if (len != 9) return error.P3_Negotiation;
                out.width = bytes.readBe16(val[0..2]);
                out.height = bytes.readBe16(val[2..4]);
                out.fps_num = bytes.readBe16(val[4..6]);
                out.fps_den = bytes.readBe16(val[6..8]);
                out.pixfmt = val[8];
                if (out.pixfmt > @backingInt(protocol.PixelFormat.p210le) or out.fps_den == 0) {
                    return error.P3_Negotiation;
                }
            },
            @backingInt(protocol.TlvType.strips) => {
                if (len != 2 or val[0] == 0 or val[0] > protocol.p2_max_strips) {
                    return error.P3_Negotiation;
                }
                out.strip_count = val[0];
                out.geometry_id = val[1];
            },
            @backingInt(protocol.TlvType.mtu_width) => {
                if (len != 2) return error.P3_Negotiation;
                out.mtu_width = bytes.readBe16(val[0..2]);
                if (out.mtu_width < protocol.p2_min_mtu_width or
                    out.mtu_width > protocol.p2_max_mtu_width)
                {
                    return error.P3_Negotiation;
                }
            },
            @backingInt(protocol.TlvType.pacing) => {
                if (len != 4) return error.P3_Negotiation;
                out.pacing_open_mbps = bytes.readBe16(val[0..2]);
                out.pacing_steady_mbps = bytes.readBe16(val[2..4]);
            },
            @backingInt(protocol.TlvType.flags) => {
                if (len != 1) return error.P3_Negotiation;
                out.flags = val[0];
            },
            @backingInt(protocol.TlvType.capabilities) => {
                if (len != 4) return error.P3_Negotiation;
                out.capabilities = bytes.readBe32(val[0..4]);
            },
            else => {}, // unknown type: skip by declared length
        }
    }

    if (present_mask & required_mask != required_mask) return error.P3_Negotiation;
    return out;
}

/// Applies the section 8.7 rules to an initiator offer and the responder's
/// local parameters. `expect_psk` is true for IKpsk2 suites.
pub fn negotiate(init_offer: *const Params, resp_local: *const Params, expect_psk: bool) Status!Params {
    if (init_offer.version != protocol.p3_version or resp_local.version != protocol.p3_version) {
        return error.P3_Version;
    }
    const common_profiles = init_offer.codec_profiles & resp_local.codec_profiles;
    if (common_profiles == 0) return error.P3_Negotiation;
    if (init_offer.width != resp_local.width or
        init_offer.height != resp_local.height or
        init_offer.fps_num != resp_local.fps_num or
        init_offer.fps_den != resp_local.fps_den or
        init_offer.pixfmt != resp_local.pixfmt)
    {
        return error.P3_Negotiation;
    }
    if (init_offer.strip_count != resp_local.strip_count or
        init_offer.geometry_id != resp_local.geometry_id)
    {
        return error.P3_Negotiation;
    }
    const common_caps = init_offer.capabilities & resp_local.capabilities;
    if (init_offer.strip_count > 16 and common_caps & protocol.Capability.feedback_ext == 0) {
        return error.P3_Negotiation;
    }
    const init_psk = init_offer.flags & protocol.NegFlag.psk_used != 0;
    if (expect_psk and !init_psk) return error.P3_Negotiation;

    const flags_or = init_offer.flags | resp_local.flags;
    const flags_and = init_offer.flags & resp_local.flags;
    return .{
        .version = protocol.p3_version,
        .role = resp_local.role,
        .codec_profiles = common_profiles,
        .width = init_offer.width,
        .height = init_offer.height,
        .fps_num = init_offer.fps_num,
        .fps_den = init_offer.fps_den,
        .pixfmt = init_offer.pixfmt,
        .strip_count = init_offer.strip_count,
        .geometry_id = init_offer.geometry_id,
        .mtu_width = @min(init_offer.mtu_width, resp_local.mtu_width),
        .pacing_open_mbps = @min(resp_local.pacing_open_mbps, init_offer.pacing_open_mbps),
        .pacing_steady_mbps = @min(resp_local.pacing_steady_mbps, init_offer.pacing_steady_mbps),
        .flags = (flags_or & protocol.NegFlag.require_auth) |
            (flags_or & protocol.NegFlag.encrypt) |
            (if (expect_psk) protocol.NegFlag.psk_used else 0) |
            (flags_and & protocol.NegFlag.audio),
        .capabilities = common_caps,
    };
}

/// Parameters used by the unit tests and the noise vector helper.
pub fn testOffer(role: u8, psk: bool) Params {
    return .{
        .version = protocol.p3_version,
        .role = role,
        .codec_profiles = (1 << @backingInt(protocol.CodecProfile.avc_422)) |
            (1 << @backingInt(protocol.CodecProfile.t4)),
        .width = 1920,
        .height = 1080,
        .fps_num = 60,
        .fps_den = 1,
        .pixfmt = @backingInt(protocol.PixelFormat.yuv422p),
        .strip_count = 9,
        .geometry_id = @backingInt(protocol.GeometryId.standard),
        .mtu_width = protocol.p2_default_mtu_width,
        .pacing_open_mbps = 350,
        .pacing_steady_mbps = 250,
        .flags = protocol.NegFlag.require_auth | protocol.NegFlag.encrypt |
            (if (psk) protocol.NegFlag.psk_used else 0),
        .capabilities = protocol.Capability.feedback_ext | protocol.Capability.cookie_supported,
    };
}

test "TLV round trip and unknown type skip" {
    const p = testOffer(@backingInt(protocol.Role.source), false);
    var buf: [max_encoded]u8 = undefined;
    const len = try encode(&p, 10, &buf);
    // Append an unknown TLV: type 0x55, length 3.
    buf[len] = 0x55;
    buf[len + 1] = 3;
    buf[len + 2] = 1;
    buf[len + 3] = 2;
    buf[len + 4] = 3;
    const dec = try decode(buf[0 .. len + 5]);
    try std.testing.expectEqual(protocol.p3_version, dec.version);
    try std.testing.expectEqual(@as(u16, 1390), dec.mtu_width);
    try std.testing.expectEqual(p.strip_count, dec.strip_count);
    try std.testing.expectEqual(p.capabilities, dec.capabilities);
}

test "TLV duplicate rejected" {
    const p = testOffer(@backingInt(protocol.Role.source), false);
    var buf: [max_encoded]u8 = undefined;
    const len = try encode(&p, 0, &buf);
    buf[len] = @backingInt(protocol.TlvType.role);
    buf[len + 1] = 1;
    buf[len + 2] = @backingInt(protocol.Role.sink);
    try std.testing.expectError(error.P3_Negotiation, decode(buf[0 .. len + 3]));
}

test "TLV wrong version and truncation" {
    const p = testOffer(@backingInt(protocol.Role.source), false);
    var buf: [max_encoded]u8 = undefined;
    _ = try encode(&p, 0, &buf);
    bytes.writeBe16(buf[2..4], 0x0200);
    try std.testing.expectError(error.P3_Version, decode(buf[0..4]));
    // Truncate inside a trailing padding TLV.
    var padded: [max_encoded]u8 = undefined;
    const padded_len = try encode(&p, 4, &padded);
    try std.testing.expectError(error.P3_Negotiation, decode(padded[0 .. padded_len - 1]));
    try std.testing.expectError(error.P3_Negotiation, decode(&.{}));
    // VERSION must come first.
    try std.testing.expectError(error.P3_Negotiation, decode(&.{ 0x02, 0x01, 0x00 }));
}

test "TLV field validation" {
    const p = testOffer(@backingInt(protocol.Role.source), false);
    var buf: [max_encoded]u8 = undefined;
    const len = try encode(&p, 0, &buf);

    // fps_den == 0 is rejected.
    var tampered = buf;
    tampered[16 + 2 + 2 + 2 + 6] = 0;
    try std.testing.expectError(error.P3_Negotiation, decode(tampered[0..len]));

    // MTU below the minimum is rejected.
    var mtu = buf;
    var pos: usize = 0;
    while (pos < len) : (pos += 2 + mtu[pos + 1]) {
        if (mtu[pos] == @backingInt(protocol.TlvType.mtu_width)) {
            bytes.writeBe16(mtu[pos + 2 ..][0..2], 255);
            break;
        }
    }
    try std.testing.expectError(error.P3_Negotiation, decode(mtu[0..len]));

    // Role out of range is rejected.
    var role = buf;
    pos = 0;
    while (pos < len) : (pos += 2 + role[pos + 1]) {
        if (role[pos] == @backingInt(protocol.TlvType.role)) {
            role[pos + 2] = 3;
            break;
        }
    }
    try std.testing.expectError(error.P3_Negotiation, decode(role[0..len]));
}

test "encode rejects a small output" {
    const p = testOffer(@backingInt(protocol.Role.source), false);
    var small: [8]u8 = undefined;
    try std.testing.expectError(error.BufferTooSmall, encode(&p, 0, &small));
}

test "negotiate applies intersection and minima" {
    const offer = testOffer(@backingInt(protocol.Role.source), false);
    var local = testOffer(@backingInt(protocol.Role.sink), false);
    local.codec_profiles = 1 << @backingInt(protocol.CodecProfile.avc_422);
    local.mtu_width = 1000;
    local.pacing_open_mbps = 100;
    const agreed = try negotiate(&offer, &local, false);
    try std.testing.expectEqual(@backingInt(protocol.Role.sink), agreed.role);
    try std.testing.expectEqual(@as(u16, 1000), agreed.mtu_width);
    try std.testing.expectEqual(@as(u16, 100), agreed.pacing_open_mbps);
    try std.testing.expectEqual(@as(u16, 250), agreed.pacing_steady_mbps);
    // No common codec profile.
    var no_common = local;
    no_common.codec_profiles = 1 << @backingInt(protocol.CodecProfile.hevc_422);
    try std.testing.expectError(error.P3_Negotiation, negotiate(&offer, &no_common, false));
}

test "negotiate enforces PSK, version and format equality" {
    const offer = testOffer(@backingInt(protocol.Role.source), true);
    var local = testOffer(@backingInt(protocol.Role.sink), true);
    const agreed = try negotiate(&offer, &local, true);
    try std.testing.expect(agreed.flags & protocol.NegFlag.psk_used != 0);

    // PSK_USED in the agreed flags reflects the negotiated suite, not the offer.
    local.flags &= ~protocol.NegFlag.psk_used;
    const agreed_no_psk_flag = try negotiate(&offer, &local, false);
    try std.testing.expect(agreed_no_psk_flag.flags & protocol.NegFlag.psk_used == 0);

    local.width = 1280;
    try std.testing.expectError(error.P3_Negotiation, negotiate(&offer, &local, false));
    local.width = offer.width;
    local.version = 0x0200;
    try std.testing.expectError(error.P3_Version, negotiate(&offer, &local, false));
    local.version = protocol.p3_version;

    // A PSK-expected responder rejects an offer without PSK_USED.
    const plain = testOffer(@backingInt(protocol.Role.source), false);
    try std.testing.expectError(error.P3_Negotiation, negotiate(&plain, &local, true));

    // More than 16 strips requires feedback-ext on both peers.
    var many = testOffer(@backingInt(protocol.Role.source), false);
    many.strip_count = 17;
    var many_local = many;
    many.capabilities = 0;
    many_local.capabilities = 0;
    try std.testing.expectError(error.P3_Negotiation, negotiate(&many, &many_local, false));
    many_local.capabilities = protocol.Capability.feedback_ext;
    try std.testing.expectError(error.P3_Negotiation, negotiate(&many, &many_local, false));
    many.capabilities = protocol.Capability.feedback_ext;
    _ = try negotiate(&many, &many_local, false);
}

test "padding is ignored and multi-byte padding decodes" {
    const p = testOffer(@backingInt(protocol.Role.source), false);
    var buf: [max_encoded + 260]u8 = undefined;
    const len = try encode(&p, 260, &buf);
    try std.testing.expectEqual(@as(u8, 0xFF), buf[len - 260 - 4]);
    try std.testing.expectEqual(@as(u8, 255), buf[len - 260 - 3]);
    try std.testing.expectEqual(@as(u8, 0xFF), buf[len - 7]);
    try std.testing.expectEqual(@as(u8, 5), buf[len - 6]);
    try std.testing.expectEqual(@as(u8, 0), buf[len - 1]);
    const dec = try decode(buf[0..len]);
    try std.testing.expectEqual(p.width, dec.width);
}
