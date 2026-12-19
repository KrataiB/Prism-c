//! P2.1 media plane wire format (specification 7.1, 7.2, 7.3, 7.6, 8.9):
//! common/data/parity header encode and decode, nonce construction, AEAD
//! seal/open, feedback and FEEDBACK_EXT, and control framing.
//!
//! Ownership: every function borrows its input buffers for the call. Output
//! buffers are written only after all capacity and length checks pass, and
//! input/output ranges must not overlap.

const std = @import("std");
const types = @import("../types.zig");
const protocol = @import("../protocol.zig");
const bytes = @import("../bytes.zig");
const crypto = @import("../crypto.zig");
const keys = @import("keys.zig");

const Status = types.Status;

pub const header_size = protocol.p2_header_size;
pub const tag_size = protocol.p2_tag_size;
pub const nonce_size = protocol.p2_nonce_size;
pub const max_mtu_width = protocol.p2_max_mtu_width;
pub const max_frags = protocol.p2_max_frags;
pub const max_strips = protocol.p2_max_strips;
pub const max_packet = protocol.p2_max_packet;
pub const fb_body_size = protocol.p2_fb_body_size;
pub const fb_ext_body_size = protocol.p2_fb_ext_body_size;

/// Decoded 24-byte DATA/PARITY (and AUDIO/CONTROL) header. `frame_id` doubles
/// as the feedback, control or audio sequence for those message types.
pub const Header = struct {
    msg_type: u8 = 0,
    flags: u8 = 0,
    codec_profile: u8 = 0,
    key_epoch: u8 = 0,
    session_id: u32 = 0,
    frame_id: u32 = 0,
    pts_90khz: u32 = 0,
    strip_id: u8 = 0,
    frag_idx: u16 = 0,
    mtu_width: u16 = 0,
    strip_size: u32 = 0,
};

/// Feedback fields (7.3). Masks are 16-bit in the base message and 64-bit in
/// FEEDBACK_EXT.
pub const Feedback = struct {
    ack_frame: u32 = 0,
    completed_mask: u64 = 0,
    repaired_mask: u64 = 0,
    stale_idr_mask: u64 = 0,
    loss_permille: u16 = 0,
    rx_jitter_us: u16 = 0,
    fec_hint: u8 = 0,
    extended: bool = false,
};

/// Control body header (8.9): `control_type | control_flags | be16(control_len)`
/// followed by `control_len` body bytes.
pub const Control = struct {
    control_type: u8 = 0,
    control_flags: u8 = 0,
    control_len: u16 = 0,
    body: []const u8 = &.{},
};

fn flagAuth(flags: u8) bool {
    return (flags & protocol.Flags.auth) != 0;
}

fn flagEncrypted(flags: u8) bool {
    return (flags & protocol.Flags.encrypted) != 0;
}

/// 12-byte AEAD nonce (7.6): direction bit (0 sender->receiver, 1
/// receiver->sender), message type, key epoch, strip/fragment, frame (or
/// sequence) id and session id.
pub fn buildNonce(dir: u8, msg_type: u8, key_epoch: u8, strip_id: u8, frag_idx: u16, frame_id_or_seq: u32, session_id: u32, out: *[nonce_size]u8) void {
    out[0] = ((dir & 1) << 7) | ((msg_type & 0x07) << 4) | (key_epoch & 0x0F);
    out[1] = 0;
    bytes.writeBe16(out[2..4], (@as(u16, strip_id & 0x1F) << 11) | (frag_idx & 0x7FF));
    bytes.writeBe32(out[4..8], frame_id_or_seq);
    bytes.writeBe32(out[8..12], session_id);
}

/// Number of fragments for a strip, or 0 when the size or mtu is out of
/// range (7.2: N = ceil(S/W) <= 2046).
pub fn fragCount(strip_size: u32, mtu_width: u16) u16 {
    if (strip_size == 0 or mtu_width < protocol.p2_min_mtu_width or
        mtu_width > protocol.p2_max_mtu_width)
    {
        return 0;
    }
    const n = (@as(u64, strip_size) + @as(u64, mtu_width) - 1) / @as(u64, mtu_width);
    if (n == 0 or n > protocol.p2_max_frags) return 0;
    return @intCast(n);
}

/// Encode the 24-byte header (7.1, 7.2). Rejects ENCRYPTED without AUTH,
/// strip_id >= 32 and frag_idx > 2046.
pub fn headerEncode(hdr: *const Header, out: *[header_size]u8) Status!void {
    if (flagEncrypted(hdr.flags) and !flagAuth(hdr.flags)) return error.Invalid;
    if (hdr.strip_id >= max_strips or hdr.frag_idx > max_frags) return error.Invalid;
    out[0] = protocol.p2_magic[0];
    out[1] = protocol.p2_magic[1];
    out[2] = ((hdr.msg_type & 0x0F) << 4) | (hdr.flags & 0x0F);
    out[3] = ((hdr.codec_profile & 0x0F) << 4) | (hdr.key_epoch & 0x0F);
    bytes.writeBe32(out[4..8], hdr.session_id);
    bytes.writeBe32(out[8..12], hdr.frame_id);
    bytes.writeBe32(out[12..16], hdr.pts_90khz);
    bytes.writeBe16(out[16..18], (@as(u16, hdr.strip_id & 0x1F) << 11) | (hdr.frag_idx & 0x7FF));
    bytes.writeBe16(out[18..20], hdr.mtu_width);
    bytes.writeBe32(out[20..24], hdr.strip_size);
}

/// Decode and validate a header from a packet of at least 24 bytes.
pub fn headerDecode(pkt: []const u8) Status!Header {
    if (pkt.len < header_size) return error.Invalid;
    if (pkt[0] != protocol.p2_magic[0] or pkt[1] != protocol.p2_magic[1]) return error.Invalid;
    const flags: u8 = pkt[2] & 0x0F;
    if (flagEncrypted(flags) and !flagAuth(flags)) return error.Invalid;
    const sf = bytes.readBe16(pkt[16..18]);
    return .{
        .msg_type = (pkt[2] >> 4) & 0x0F,
        .flags = flags,
        .codec_profile = (pkt[3] >> 4) & 0x0F,
        .key_epoch = pkt[3] & 0x0F,
        .session_id = bytes.readBe32(pkt[4..8]),
        .frame_id = bytes.readBe32(pkt[8..12]),
        .pts_90khz = bytes.readBe32(pkt[12..16]),
        .strip_id = @intCast((sf >> 11) & 0x1F),
        .frag_idx = sf & 0x7FF,
        .mtu_width = bytes.readBe16(pkt[18..20]),
        .strip_size = bytes.readBe32(pkt[20..24]),
    };
}

/// Seal one P2.1 datagram (7.6): header, payload and, with AUTH, a 16-byte
/// tag. With AUTH the header's session id and key epoch come from the key
/// schedule. `out_pkt` and `payload` must not overlap.
pub fn sealPacket(
    hdr: *const Header,
    ks: ?*keys.MediaContext,
    dir: u8,
    payload: []const u8,
    out_pkt: []u8,
    out_len: *usize,
) Status!void {
    if (ks) |k| {
        if (k.key_len == 0) return error.State;
    }
    if (payload.len > max_mtu_width) return error.Invalid;

    const auth = flagAuth(hdr.flags);
    const enc = flagEncrypted(hdr.flags);
    if (enc and !auth) return error.Invalid;
    const total = header_size + payload.len + (if (auth) tag_size else 0);
    if (out_pkt.len < total) return error.BufferTooSmall;

    var h = hdr.*;
    if (auth) {
        const k = ks orelse return error.Invalid;
        h.key_epoch = k.current_epoch;
        h.session_id = k.session_id;
    }
    try headerEncode(&h, out_pkt[0..header_size]);

    if (!auth) {
        @memcpy(out_pkt[header_size..][0..payload.len], payload);
        out_len.* = total;
        return;
    }

    const k = ks.?;
    var nonce: [nonce_size]u8 = undefined;
    buildNonce(dir, h.msg_type, h.key_epoch, h.strip_id, h.frag_idx, h.frame_id, h.session_id, &nonce);

    var key: [32]u8 = @splat(0);
    defer crypto.zeroize(&key);
    try keys.lookupKey(k, k.cur_key, dir, &key);

    const tag: *[tag_size]u8 = out_pkt[header_size + payload.len ..][0..tag_size];
    if (enc) {
        try crypto.aeadSeal(k.alg, key[0..k.key_len], &nonce, out_pkt[0..header_size], payload, out_pkt[header_size..][0..payload.len], tag);
    } else {
        // AUTH-only: AAD = header || payload, empty plaintext.
        @memcpy(out_pkt[header_size..][0..payload.len], payload);
        try crypto.aeadSeal(k.alg, key[0..k.key_len], &nonce, out_pkt[0 .. header_size + payload.len], &.{}, &.{}, tag);
    }

    k.epoch_pkt_count += 1;
    k.session_pkt_count += 1;
    // 8.10: 2^30 packets per epoch or 2^31 per session forces a rehandshake.
    if (k.epoch_pkt_count >= session_max_pkts or k.session_pkt_count >= session_max_pkts) {
        k.rehandshake_required = true;
    }
    out_len.* = total;
}

/// 2^31 packets per session (8.10); the epoch budget is 2^30 (keys.needsRotation).
const session_max_pkts: u64 = 1 << 31;

/// Open and verify one P2.1 datagram. With `require_auth`, unauthenticated
/// datagrams are rejected. The payload is written to `out_payload` only after
/// authentication succeeds; `out_payload` and `pkt` must not overlap.
pub fn openPacket(
    pkt: []const u8,
    ks: ?*const keys.MediaContext,
    dir: u8,
    now_ns: u64,
    require_auth: bool,
    out_hdr: *Header,
    out_payload: []u8,
    out_payload_len: *usize,
) Status!void {
    if (ks) |k| {
        if (k.key_len == 0) return error.State;
    }
    const h = try headerDecode(pkt);
    if (ks) |k| {
        if (h.session_id != k.session_id) return error.P2_Session;
    }
    const auth = flagAuth(h.flags);
    const enc = flagEncrypted(h.flags);
    if (require_auth and !auth) return error.P2_Auth;
    const overhead = header_size + (if (auth) tag_size else 0);
    if (pkt.len < overhead) return error.Invalid;
    const pay_len = pkt.len - overhead;
    if (pay_len > out_payload.len) return error.BufferTooSmall;

    if (!auth) {
        @memcpy(out_payload[0..pay_len], pkt[header_size..][0..pay_len]);
        out_hdr.* = h;
        out_payload_len.* = pay_len;
        return;
    }
    const k = ks orelse return error.P2_Auth;

    var key: [32]u8 = @splat(0);
    defer crypto.zeroize(&key);
    keys.lookup(k, h.key_epoch, dir, now_ns, &key) catch return error.P2_Auth;

    var nonce: [nonce_size]u8 = undefined;
    buildNonce(dir, h.msg_type, h.key_epoch, h.strip_id, h.frag_idx, h.frame_id, h.session_id, &nonce);
    const tag = pkt[header_size + pay_len ..][0..tag_size].*;

    if (enc) {
        try crypto.aeadOpen(k.alg, key[0..k.key_len], &nonce, pkt[0..header_size], pkt[header_size..][0..pay_len], tag, out_payload[0..pay_len]);
    } else {
        crypto.aeadOpen(k.alg, key[0..k.key_len], &nonce, pkt[0 .. header_size + pay_len], &.{}, tag, &.{}) catch return error.P2_Auth;
        @memcpy(out_payload[0..pay_len], pkt[header_size..][0..pay_len]);
    }
    out_hdr.* = h;
    out_payload_len.* = pay_len;
}

/// Encode a FEEDBACK (0x4) or FEEDBACK_EXT (0x7) message. The extended form is
/// used when requested or when any mask needs a bit above 15 (7.3).
pub fn encodeFeedback(
    fb: *const Feedback,
    fb_seq: u32,
    flags: u8,
    mtu_width: u16,
    ks: ?*keys.MediaContext,
    out_pkt: []u8,
    out_len: *usize,
) Status!void {
    const ext = fb.extended or (fb.completed_mask | fb.repaired_mask | fb.stale_idr_mask) > 0xFFFF;
    var body: [fb_ext_body_size]u8 = @splat(0);
    const body_len: u32 = if (!ext) blk: {
        bytes.writeBe32(body[0..4], fb.ack_frame);
        bytes.writeBe16(body[4..6], @truncate(fb.completed_mask));
        bytes.writeBe16(body[6..8], @truncate(fb.repaired_mask));
        bytes.writeBe16(body[8..10], @truncate(fb.stale_idr_mask));
        bytes.writeBe16(body[10..12], fb.loss_permille);
        bytes.writeBe16(body[12..14], fb.rx_jitter_us);
        body[14] = fb.fec_hint;
        body[15] = 0; // reserved
        break :blk @intCast(fb_body_size);
    } else blk: {
        bytes.writeBe32(body[0..4], fb.ack_frame);
        bytes.writeBe64(body[4..12], fb.completed_mask);
        bytes.writeBe64(body[12..20], fb.repaired_mask);
        bytes.writeBe64(body[20..28], fb.stale_idr_mask);
        bytes.writeBe16(body[28..30], fb.loss_permille);
        bytes.writeBe16(body[30..32], fb.rx_jitter_us);
        body[32] = fb.fec_hint;
        break :blk @intCast(fb_ext_body_size);
    };

    const hdr: Header = .{
        .msg_type = @backingInt(if (ext) protocol.MsgType.feedback_ext else protocol.MsgType.feedback),
        .flags = flags,
        .codec_profile = 0,
        .key_epoch = if (ks) |k| k.current_epoch else 0,
        .session_id = if (ks) |k| k.session_id else 0,
        .frame_id = fb_seq,
        .pts_90khz = 0,
        .strip_id = 0,
        .frag_idx = 0,
        .mtu_width = mtu_width,
        .strip_size = body_len,
    };
    try sealPacket(&hdr, ks, 1, body[0..body_len], out_pkt, out_len); // rx -> tx
}

/// Decode a FEEDBACK or FEEDBACK_EXT message. `out_fb` is zeroed first and
/// only filled on success.
pub fn decodeFeedback(
    pkt: []const u8,
    ks: ?*const keys.MediaContext,
    now_ns: u64,
    require_auth: bool,
    out_fb: *Feedback,
    out_fb_seq: ?*u32,
) Status!void {
    var body: [fb_ext_body_size]u8 = undefined;
    var hdr: Header = .{};
    var body_len: usize = 0;
    try openPacket(pkt, ks, 1, now_ns, require_auth, &hdr, &body, &body_len); // rx -> tx
    out_fb.* = .{};
    if (hdr.msg_type == @backingInt(protocol.MsgType.feedback)) {
        if (body_len != fb_body_size) return error.Invalid;
        out_fb.ack_frame = bytes.readBe32(body[0..4]);
        out_fb.completed_mask = bytes.readBe16(body[4..6]);
        out_fb.repaired_mask = bytes.readBe16(body[6..8]);
        out_fb.stale_idr_mask = bytes.readBe16(body[8..10]);
        out_fb.loss_permille = bytes.readBe16(body[10..12]);
        out_fb.rx_jitter_us = bytes.readBe16(body[12..14]);
        out_fb.fec_hint = body[14];
        out_fb.extended = false;
    } else if (hdr.msg_type == @backingInt(protocol.MsgType.feedback_ext)) {
        if (body_len != fb_ext_body_size) return error.Invalid;
        out_fb.ack_frame = bytes.readBe32(body[0..4]);
        out_fb.completed_mask = bytes.readBe64(body[4..12]);
        out_fb.repaired_mask = bytes.readBe64(body[12..20]);
        out_fb.stale_idr_mask = bytes.readBe64(body[20..28]);
        out_fb.loss_permille = bytes.readBe16(body[28..30]);
        out_fb.rx_jitter_us = bytes.readBe16(body[30..32]);
        out_fb.fec_hint = body[32];
        out_fb.extended = true;
    } else {
        return error.Invalid;
    }
    if (out_fb_seq) |seq| seq.* = hdr.frame_id;
}

/// Encode a CONTROL message (8.9): AUTH is always set, frame_id is the
/// control sequence and strip_size is the body length.
pub fn encodeControl(
    ctrl_type: u8,
    ctrl_flags: u8,
    body: []const u8,
    ctrl_seq: u32,
    mtu_width: u16,
    flags: u8,
    dir: u8,
    ks: ?*keys.MediaContext,
    out_pkt: []u8,
    out_len: *usize,
) Status!void {
    if (body.len > std.math.maxInt(u16)) return error.Invalid;
    if (body.len + 4 > max_mtu_width) return error.Invalid;
    var payload: [max_mtu_width]u8 = undefined;
    payload[0] = ctrl_type;
    payload[1] = ctrl_flags;
    bytes.writeBe16(payload[2..4], @intCast(body.len));
    @memcpy(payload[4..][0..body.len], body);
    const pay_len: u32 = @intCast(body.len + 4);

    const hdr: Header = .{
        .msg_type = @backingInt(protocol.MsgType.control),
        .flags = flags | protocol.Flags.auth,
        .codec_profile = 0,
        .key_epoch = if (ks) |k| k.current_epoch else 0,
        .session_id = if (ks) |k| k.session_id else 0,
        .frame_id = ctrl_seq,
        .pts_90khz = 0,
        .strip_id = 0,
        .frag_idx = 0,
        .mtu_width = mtu_width,
        .strip_size = pay_len,
    };
    try sealPacket(&hdr, ks, dir, payload[0..pay_len], out_pkt, out_len);
}

/// Decode and verify a CONTROL message. The caller-provided body buffer must
/// hold the whole body or BufferTooSmall is returned before any output.
pub fn decodeControl(
    pkt: []const u8,
    ks: ?*const keys.MediaContext,
    expected_dir: u8,
    now_ns: u64,
    require_auth: bool,
    out_ctrl_type: ?*u8,
    out_ctrl_flags: ?*u8,
    out_body: []u8,
    out_body_len: ?*u16,
    out_ctrl_seq: ?*u32,
) Status!void {
    var payload: [max_mtu_width]u8 = undefined;
    var hdr: Header = .{};
    var pay_len: usize = 0;
    try openPacket(pkt, ks, expected_dir, now_ns, require_auth, &hdr, &payload, &pay_len);
    // 8.9: CONTROL is never fragmented; strip_size is the body length.
    if (hdr.msg_type != @backingInt(protocol.MsgType.control) or pay_len < 4 or hdr.strip_size != pay_len) {
        return error.Invalid;
    }
    const ctype = payload[0];
    const cflags = payload[1];
    const clen = bytes.readBe16(payload[2..4]);
    if (@as(usize, clen) + 4 != pay_len) return error.Invalid;
    if (clen > out_body.len) return error.BufferTooSmall;
    if (clen > 0) @memcpy(out_body[0..clen], payload[4..][0..clen]);
    if (out_ctrl_type) |t| t.* = ctype;
    if (out_ctrl_flags) |f| f.* = cflags;
    if (out_body_len) |l| l.* = clen;
    if (out_ctrl_seq) |s| s.* = hdr.frame_id;
}

// ---------------------------------------------------------------------------
// Tests

const testing = std.testing;

test "nonce bit layout (Section 7.6)" {
    var nonce: [12]u8 = undefined;
    // dir=1 -> 0x80; AUDIO 0x8 & 0x7 = 0; epoch 5.
    buildNonce(1, @backingInt(protocol.MsgType.audio), 0x05, 3, 0x123, 0xDEAD_BEEF, 0x1122_3344, &nonce);
    try testing.expectEqual(@as(u8, 0x85), nonce[0]);
    try testing.expectEqual(@as(u8, 0x00), nonce[1]);
    try testing.expectEqual(@as(u16, (3 << 11) | 0x123), bytes.readBe16(nonce[2..4]));
    try testing.expectEqual(@as(u32, 0xDEAD_BEEF), bytes.readBe32(nonce[4..8]));
    try testing.expectEqual(@as(u32, 0x1122_3344), bytes.readBe32(nonce[8..12]));
}

test "header encode rejects ENCRYPTED without AUTH" {
    const bad: Header = .{
        .msg_type = @backingInt(protocol.MsgType.data),
        .flags = protocol.Flags.encrypted,
        .codec_profile = @backingInt(protocol.CodecProfile.t4),
        .mtu_width = 1390,
        .strip_size = 100,
    };
    var buf: [header_size]u8 = undefined;
    try testing.expectError(error.Invalid, headerEncode(&bad, &buf));
}

test "header round trip and field packing" {
    const h: Header = .{
        .msg_type = @backingInt(protocol.MsgType.parity),
        .flags = protocol.Flags.auth | protocol.Flags.last_strip,
        .codec_profile = @backingInt(protocol.CodecProfile.avc_422),
        .key_epoch = 15,
        .session_id = 0xA1B2_C3D4,
        .frame_id = 7,
        .pts_90khz = 90000,
        .strip_id = 31,
        .frag_idx = 2046,
        .mtu_width = 8932,
        .strip_size = 18_000_000,
    };
    var buf: [header_size]u8 = undefined;
    try headerEncode(&h, &buf);
    try testing.expectEqualSlices(u8, &[_]u8{ 'P', '2' }, buf[0..2]);
    try testing.expectEqual(@as(u8, 0x2A), buf[2]); // msg 2, flags 0xA
    try testing.expectEqual(@as(u8, 0x1F), buf[3]); // profile 1, epoch 15
    const d = try headerDecode(&buf);
    try testing.expectEqual(@as(u8, 2), d.msg_type);
    try testing.expectEqual(@as(u8, 0xA), d.flags);
    try testing.expectEqual(@as(u8, 1), d.codec_profile);
    try testing.expectEqual(@as(u8, 15), d.key_epoch);
    try testing.expectEqual(@as(u32, 0xA1B2_C3D4), d.session_id);
    try testing.expectEqual(@as(u32, 7), d.frame_id);
    try testing.expectEqual(@as(u32, 90_000), d.pts_90khz);
    try testing.expectEqual(@as(u8, 31), d.strip_id);
    try testing.expectEqual(@as(u16, 2046), d.frag_idx);
    try testing.expectEqual(@as(u16, 8932), d.mtu_width);
    try testing.expectEqual(@as(u32, 18_000_000), d.strip_size);
}

test "header decode rejects truncation, magic and ENCRYPTED-only flags" {
    var buf: [header_size]u8 = @splat(0);
    buf[0] = 'P';
    buf[1] = '2';
    try testing.expectError(error.Invalid, headerDecode(buf[0 .. header_size - 1]));
    buf[0] = 'X';
    try testing.expectError(error.Invalid, headerDecode(&buf));
    buf[0] = 'P';
    buf[2] = protocol.Flags.encrypted;
    try testing.expectError(error.Invalid, headerDecode(&buf));
}

test "fragment count bounds" {
    try testing.expectEqual(@as(u16, 1), fragCount(1, 1390));
    try testing.expectEqual(@as(u16, 1), fragCount(1390, 1390));
    try testing.expectEqual(@as(u16, 2), fragCount(1391, 1390));
    try testing.expectEqual(@as(u16, 0), fragCount(0, 1390));
    try testing.expectEqual(@as(u16, 0), fragCount(100, 255));
    try testing.expectEqual(@as(u16, 0), fragCount(100, 8933));
    try testing.expectEqual(@as(u16, 2046), fragCount(2046 * 8932, 8932));
    try testing.expectEqual(@as(u16, 0), fragCount(2046 * 8932 + 1, 8932));
}

fn initTestKeys(ks: *keys.MediaContext, alg: crypto.AeadAlg, sid: u32) void {
    var master: [32]u8 = undefined;
    var salt: [32]u8 = undefined;
    for (0..32) |i| {
        master[i] = @intCast(i + 1);
        salt[i] = @intCast(0xA0 + i);
    }
    keys.init(ks, &master, &salt, sid, alg, 5 * std.time.ns_per_s, std.time.ns_per_s) catch unreachable;
}

test "AEAD seal/open round trip and tamper rejection for both algorithms" {
    const algs = [_]crypto.AeadAlg{ .aes_128_gcm, .chacha20_poly1305 };
    for (algs) |alg| {
        var ks: keys.MediaContext = undefined;
        initTestKeys(&ks, alg, 0xCAFE_BABE);
        defer keys.zeroizeAll(&ks);

        var payload: [64]u8 = undefined;
        for (0..payload.len) |i| payload[i] = @intCast(i);

        for (0..2) |enc_mode| {
            var pkt: [256]u8 = undefined;
            var out: [256]u8 = undefined;
            var pkt_len: usize = 0;
            var out_len: usize = 0;
            const h: Header = .{
                .msg_type = @backingInt(protocol.MsgType.data),
                .flags = protocol.Flags.auth | (if (enc_mode == 1) protocol.Flags.encrypted else 0),
                .codec_profile = @backingInt(protocol.CodecProfile.t4),
                .session_id = 0xCAFE_BABE, // overwritten from the schedule on seal
                .frame_id = 42,
                .pts_90khz = 63_000,
                .strip_id = 2,
                .frag_idx = 0,
                .mtu_width = 1390,
                .strip_size = 64,
            };
            try sealPacket(&h, &ks, 0, &payload, &pkt, &pkt_len);
            try testing.expectEqual(header_size + payload.len + tag_size, pkt_len);
            if (enc_mode == 1) {
                try testing.expect(!std.mem.eql(u8, pkt[header_size..][0..payload.len], &payload));
            } else {
                try testing.expectEqualSlices(u8, &payload, pkt[header_size..][0..payload.len]);
            }

            var dh: Header = .{};
            try openPacket(pkt[0..pkt_len], &ks, 0, std.time.ns_per_s, true, &dh, &out, &out_len);
            try testing.expectEqual(@as(usize, payload.len), out_len);
            try testing.expectEqualSlices(u8, &payload, out[0..out_len]);
            try testing.expectEqual(@as(u8, ks.current_epoch), dh.key_epoch);

            // Flip one tag bit: authentication failure.
            pkt[pkt_len - 1] ^= 0x01;
            try testing.expectError(error.P2_Auth, openPacket(pkt[0..pkt_len], &ks, 0, std.time.ns_per_s, true, &dh, &out, &out_len));
        }
    }
}

test "epoch rotation and grace window" {
    var ks: keys.MediaContext = undefined;
    initTestKeys(&ks, .aes_128_gcm, 0x1234_5678);
    defer keys.zeroizeAll(&ks);
    var k0: [16]u8 = undefined;
    @memcpy(&k0, ks.cur_key[0..16]);

    var pkt0: [256]u8 = undefined;
    var out: [256]u8 = undefined;
    var plen0: usize = 0;
    var olen: usize = 0;
    const pay = "hello-epoch-0!!";
    const h: Header = .{
        .msg_type = @backingInt(protocol.MsgType.data),
        .flags = protocol.Flags.auth | protocol.Flags.encrypted,
        .codec_profile = @backingInt(protocol.CodecProfile.raw),
        .mtu_width = 1390,
        .strip_size = pay.len,
    };
    try sealPacket(&h, &ks, 0, pay, &pkt0, &plen0);

    // Rotate to epoch 1 at t = 10s; grace 5s -> deadline t = 15s.
    try keys.rotate(&ks, 10 * std.time.ns_per_s);
    try testing.expectEqual(@as(u8, 1), ks.current_epoch);
    try testing.expect(!std.mem.eql(u8, &k0, ks.cur_key[0..16]));

    var dh: Header = .{};
    try openPacket(pkt0[0..plen0], &ks, 0, 14 * std.time.ns_per_s, true, &dh, &out, &olen);
    try testing.expectError(error.P2_Auth, openPacket(pkt0[0..plen0], &ks, 0, 16 * std.time.ns_per_s, true, &dh, &out, &olen));

    // The generation separates keys even when the epoch label wraps to 0.
    var k0_gen16: [32]u8 = undefined;
    try keys.deriveEpoch(&ks, 0, 16, &k0_gen16);
    try testing.expect(!std.mem.eql(u8, &k0, k0_gen16[0..16]));
}

test "feedback base and extended round trip" {
    var ks: keys.MediaContext = undefined;
    initTestKeys(&ks, .chacha20_poly1305, 0x7777_7777);
    defer keys.zeroizeAll(&ks);

    var fb: Feedback = .{
        .ack_frame = 55,
        .completed_mask = 0x01FF,
        .repaired_mask = 0x0004,
        .stale_idr_mask = 0x0010,
        .loss_permille = 25,
        .rx_jitter_us = 350,
        .fec_hint = @backingInt(protocol.FecHint.xor),
    };
    var pkt: [256]u8 = undefined;
    var plen: usize = 0;
    try encodeFeedback(&fb, 1, protocol.Flags.auth | protocol.Flags.encrypted, 1390, &ks, &pkt, &plen);
    var dfb: Feedback = .{};
    var seq: u32 = 0;
    try decodeFeedback(pkt[0..plen], &ks, std.time.ns_per_s, true, &dfb, &seq);
    try testing.expect(!dfb.extended);
    try testing.expectEqual(@as(u32, 1), seq);
    try testing.expectEqual(@as(u32, 55), dfb.ack_frame);
    try testing.expectEqual(@as(u64, 0x01FF), dfb.completed_mask);
    try testing.expectEqual(@as(u64, 0x0004), dfb.repaired_mask);
    try testing.expectEqual(@as(u64, 0x0010), dfb.stale_idr_mask);
    try testing.expectEqual(@as(u16, 25), dfb.loss_permille);
    try testing.expectEqual(@as(u16, 350), dfb.rx_jitter_us);

    // A mask above bit 15 forces FEEDBACK_EXT.
    fb.completed_mask = (1 << 20) | 0x3;
    try encodeFeedback(&fb, 2, protocol.Flags.auth | protocol.Flags.encrypted, 1390, &ks, &pkt, &plen);
    try decodeFeedback(pkt[0..plen], &ks, std.time.ns_per_s, true, &dfb, &seq);
    try testing.expect(dfb.extended);
    try testing.expectEqual(@as(u32, 2), seq);
    try testing.expectEqual(@as(u64, (1 << 20) | 0x3), dfb.completed_mask);
    try testing.expectEqual(@as(u64, 0x0010), dfb.stale_idr_mask);
}

test "feedback decode rejects a wrong body length" {
    // Unauthenticated framing so the body-length check is reachable.
    var hdr: Header = .{
        .msg_type = @backingInt(protocol.MsgType.feedback),
        .mtu_width = 1390,
        .frame_id = 1,
        .strip_size = 15, // base feedback body is 16 bytes
    };
    var pkt: [128]u8 = undefined;
    try headerEncode(&hdr, pkt[0..header_size]);
    @memset(pkt[header_size..][0..15], 0);
    var dfb: Feedback = .{};
    try testing.expectError(error.Invalid, decodeFeedback(pkt[0 .. header_size + 15], null, 0, false, &dfb, null));

    // A FEEDBACK_EXT header carrying a base-size body is also rejected.
    hdr.msg_type = @backingInt(protocol.MsgType.feedback_ext);
    hdr.strip_size = fb_body_size;
    try headerEncode(&hdr, pkt[0..header_size]);
    @memset(pkt[header_size..][0..fb_body_size], 0);
    try testing.expectError(error.Invalid, decodeFeedback(pkt[0 .. header_size + fb_body_size], null, 0, false, &dfb, null));
}

test "control framing round trip and body validation" {
    var ks: keys.MediaContext = undefined;
    initTestKeys(&ks, .aes_128_gcm, 0x0102_0304);
    defer keys.zeroizeAll(&ks);

    const body = [_]u8{ 0xDE, 0xAD, 0xBE, 0xEF, 0x01 };
    var pkt: [256]u8 = undefined;
    var plen: usize = 0;
    try encodeControl(@backingInt(protocol.CtrlType.stats), 0x2, &body, 5, 1390, protocol.Flags.auth, 0, &ks, &pkt, &plen);

    var out_body: [64]u8 = undefined;
    var ctype: u8 = 0;
    var cflags: u8 = 0;
    var clen: u16 = 0;
    var cseq: u32 = 0;
    try decodeControl(pkt[0..plen], &ks, 0, std.time.ns_per_s, true, &ctype, &cflags, &out_body, &clen, &cseq);
    try testing.expectEqual(@as(u8, @backingInt(protocol.CtrlType.stats)), ctype);
    try testing.expectEqual(@as(u8, 0x2), cflags);
    try testing.expectEqual(@as(u16, body.len), clen);
    try testing.expectEqual(@as(u32, 5), cseq);
    try testing.expectEqualSlices(u8, &body, out_body[0..clen]);

    // Wrong direction is an authentication failure.
    try testing.expectError(error.P2_Auth, decodeControl(pkt[0..plen], &ks, 1, std.time.ns_per_s, true, &ctype, &cflags, &out_body, &clen, &cseq));

    // An undersized body buffer is rejected before any copy.
    var small: [2]u8 = undefined;
    try testing.expectError(error.BufferTooSmall, decodeControl(pkt[0..plen], &ks, 0, std.time.ns_per_s, true, &ctype, &cflags, &small, &clen, &cseq));

    // A control body beyond the MTU budget is rejected at encode time.
    var huge: [max_mtu_width]u8 = @splat(0);
    try testing.expectError(error.Invalid, encodeControl(1, 0, &huge, 0, 1390, 0, 0, &ks, &pkt, &plen));
}

test "control body length mismatch is invalid (unauthenticated framing)" {
    // header strip_size 7 but control_len declares 4: 4 + 4 != 7.
    var hdr: Header = .{
        .msg_type = @backingInt(protocol.MsgType.control),
        .mtu_width = 1390,
        .strip_size = 7,
    };
    var pkt: [64]u8 = @splat(0);
    try headerEncode(&hdr, pkt[0..header_size]);
    pkt[header_size] = 1; // control type
    pkt[header_size + 1] = 0; // control flags
    bytes.writeBe16(pkt[header_size + 2 ..][0..2], 4);
    var body: [16]u8 = undefined;
    var clen: u16 = 0;
    try testing.expectError(error.Invalid, decodeControl(pkt[0 .. header_size + 7], null, 0, 0, false, null, null, &body, &clen, null));
    // A non-control message type is also invalid here.
    hdr.msg_type = @backingInt(protocol.MsgType.data);
    try headerEncode(&hdr, pkt[0..header_size]);
    try testing.expectError(error.Invalid, decodeControl(pkt[0 .. header_size + 7], null, 0, 0, false, null, null, &body, &clen, null));
}

test "seal capacity preflight leaves outputs untouched" {
    const hdr: Header = .{ .msg_type = @backingInt(protocol.MsgType.data), .mtu_width = 256 };
    var out: [32]u8 = @splat(0xA5);
    const expected = out;
    var len: usize = 123;

    // Payload above the maximum MTU width is rejected as invalid.
    var big: [max_mtu_width + 1]u8 = @splat(0);
    try testing.expectError(error.Invalid, sealPacket(&hdr, null, 0, &big, &out, &len));
    // A payload that fits the MTU but not the output buffer is BufferTooSmall.
    try testing.expectError(error.BufferTooSmall, sealPacket(&hdr, null, 0, big[0..16], &out, &len));
    try testing.expectEqual(@as(usize, 123), len);
    try testing.expectEqualSlices(u8, &expected, &out);
}
