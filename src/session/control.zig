//! HELLO framing and the post-handshake control plane (specification 8.5,
//! 8.9, 8.10): control message emission and dispatch, media-based session
//! confirmation and epoch rotation.
//!
//! Functions here operate on a live `session.Session` borrowed for the call;
//! none allocates or performs I/O. `helloDecode` returns a body that borrows
//! the input datagram.

const std = @import("std");
const types = @import("../types.zig");
const protocol = @import("../protocol.zig");
const bytes = @import("../bytes.zig");
const crypto = @import("../crypto.zig");
const media = @import("../media/wire.zig");
const keys = @import("../media/keys.zig");
const session = @import("session.zig");

pub const Status = types.Status;
const Session = session.Session;

/// Decoded P3 HELLO datagram: the 4-byte sub-header plus a body borrowing the
/// packet.
pub const Hello = struct {
    hs_type: u8 = 0,
    hs_flags: u8 = 0,
    body: []const u8 = &.{},
};

/// Encodes a HELLO datagram (8.5): 4-byte P2.1 common header with msg_type
/// HELLO, no AUTH, then `hs_type | hs_flags | be16(body_len) | body`.
/// COOKIE_PRESENT is the only flag that survives; reserved bits are cleared.
pub fn helloEncode(hs_type: u8, hs_flags: u8, body: []const u8, out: []u8) Status!usize {
    const total = protocol.p2_common_size + protocol.hs_subheader_size + body.len;
    if (total > protocol.hs_max_udp_payload) return error.Invalid; // 8.5: <= 512B incl IP/UDP
    if (out.len < total) return error.BufferTooSmall;
    out[0] = protocol.p2_magic[0];
    out[1] = protocol.p2_magic[1];
    out[2] = @as(u8, @backingInt(protocol.MsgType.hello)) << 4; // flags = 0, AUTH MUST NOT be set
    out[3] = 0; // codec_profile = 0, key_epoch = 0
    out[4] = hs_type;
    out[5] = hs_flags & protocol.hs_flag_cookie_present;
    bytes.writeBe16(out[6..8], @intCast(body.len));
    @memcpy(out[8..][0..body.len], body);
    return total;
}

/// Decodes and validates a HELLO datagram. Reserved hs_flags bits are ignored
/// on receive (8.5). `body` borrows `pkt`.
pub fn helloDecode(pkt: []const u8) Status!Hello {
    if (pkt.len < 8 or pkt.len > protocol.hs_max_udp_payload) return error.Invalid;
    if (pkt[0] != protocol.p2_magic[0] or pkt[1] != protocol.p2_magic[1]) return error.Invalid;
    if (pkt[2] != (@as(u8, @backingInt(protocol.MsgType.hello)) << 4) or pkt[3] != 0) {
        return error.Invalid;
    }
    const body_len = bytes.readBe16(pkt[6..8]);
    if (8 + @as(usize, body_len) != pkt.len) return error.Invalid;
    return .{
        .hs_type = pkt[4],
        .hs_flags = pkt[5] & protocol.hs_flag_cookie_present,
        .body = pkt[8..],
    };
}

fn txFlags(s: *const Session) u8 {
    var flags: u8 = protocol.Flags.auth;
    if (s.agreed.flags & protocol.NegFlag.encrypt != 0) flags |= protocol.Flags.encrypted;
    return flags;
}

fn txDir(s: *const Session) u8 {
    return if (s.is_initiator) 0 else 1;
}

/// Encodes a CONTROL message under the current session key and advances the
/// control sequence. Updates the last-transmit time on success.
pub fn emitControl(s: *Session, ctrl_type: u8, body: []const u8, now_ns: u64, out: []u8) Status!usize {
    var out_len: usize = 0;
    try media.encodeControl(ctrl_type, 0, body, s.ctrl_seq_tx, s.agreed.mtu_width, txFlags(s), txDir(s), &s.media_keys, out, &out_len);
    s.ctrl_seq_tx +%= 1;
    s.last_tx_ns = now_ns;
    return out_len;
}

/// Swaps pending keys into place once the peer proves possession of them and
/// promotes CONFIRMING to ESTABLISHED.
fn confirmMedia(s: *Session, pending: bool, now_ns: u64) void {
    if (pending) {
        keys.zeroizeAll(&s.media_keys);
        s.media_keys = s.pending_keys;
        keys.zeroizeAll(&s.pending_keys);
        s.has_pending_keys = false;
        s.rekey_request_sent = false;
        s.ctrl_seq_tx = 0;
    }
    if (pending or s.state == .confirming) {
        s.state = .established;
        s.state_enter_ns = now_ns;
    }
    s.last_rx_ns = now_ns;
}

/// Verifies a media/feedback datagram as session confirmation when
/// HELLO_CONFIRM was lost. The payload is not dispatched.
pub fn onMedia(s: *Session, pkt: []const u8, now_ns: u64) Status!void {
    if (s.closed or !s.has_media_keys) return error.State;
    if (!s.validTime(now_ns)) return error.Invalid;

    const hdr = try media.headerDecode(pkt);
    if (hdr.msg_type != @backingInt(protocol.MsgType.data) and
        hdr.msg_type != @backingInt(protocol.MsgType.parity) and
        hdr.msg_type != @backingInt(protocol.MsgType.audio) and
        hdr.msg_type != @backingInt(protocol.MsgType.feedback) and
        hdr.msg_type != @backingInt(protocol.MsgType.feedback_ext))
    {
        return error.Invalid;
    }

    var payload: [protocol.p2_max_mtu_width]u8 = undefined;
    defer crypto.zeroize(&payload);
    var payload_len: usize = 0;
    var out_hdr: media.Header = .{};
    const dir: u8 = if (s.is_initiator) 1 else 0;

    var pending = false;
    var opened = false;
    if (s.has_pending_keys) {
        if (media.openPacket(pkt, &s.pending_keys, dir, now_ns, true, &out_hdr, &payload, &payload_len)) |_| {
            pending = true;
            opened = true;
        } else |_| {}
    }
    if (!opened) {
        try media.openPacket(pkt, &s.media_keys, dir, now_ns, true, &out_hdr, &payload, &payload_len);
    }
    confirmMedia(s, pending, now_ns);
}

/// Handles an incoming CONTROL datagram (including HELLO_CONFIRM, KEEPALIVE,
/// EPOCH_ADVANCE, REKEY_REQUEST and CLOSE). Returns the length of an optional
/// reply written to `out_reply`; zero means no reply.
pub fn onControl(s: *Session, pkt: []const u8, now_ns: u64, out_reply: ?[]u8) Status!usize {
    if (s.closed or !s.has_media_keys) return error.State;
    if (!s.validTime(now_ns)) return error.Invalid;

    const expected_dir: u8 = if (s.is_initiator) 1 else 0;
    var ctype: u8 = 0;
    var body: [256]u8 = undefined;
    var body_len: u16 = 0;

    // Pending rekey keys first (responder awaiting the new HELLO_CONFIRM).
    var used_pending = false;
    if (s.has_pending_keys) {
        if (media.decodeControl(pkt, &s.pending_keys, expected_dir, now_ns, true, &ctype, null, &body, &body_len, null)) |_| {
            used_pending = true;
        } else |_| {}
    }
    if (!used_pending) {
        try media.decodeControl(pkt, &s.media_keys, expected_dir, now_ns, true, &ctype, null, &body, &body_len, null);
    }

    if ((ctype == @backingInt(protocol.CtrlType.keepalive) and body_len != 0) or
        ((ctype == @backingInt(protocol.CtrlType.epoch_advance) or
            ctype == @backingInt(protocol.CtrlType.rekey_request) or
            ctype == @backingInt(protocol.CtrlType.close)) and body_len != 1) or
        (ctype == @backingInt(protocol.CtrlType.stats) and body_len != 12) or
        (ctype == @backingInt(protocol.CtrlType.mtu_probe) and body_len < 2))
    {
        return error.Invalid;
    }

    confirmMedia(s, used_pending, now_ns);

    const flags = txFlags(s);
    const dir = txDir(s);

    switch (ctype) {
        @backingInt(protocol.CtrlType.keepalive) => return 0,
        @backingInt(protocol.CtrlType.mtu_probe) => {
            if (body_len >= 2) {
                if (out_reply) |buf| {
                    var out_len: usize = 0;
                    const seq = s.ctrl_seq_tx;
                    s.ctrl_seq_tx +%= 1;
                    try media.encodeControl(@backingInt(protocol.CtrlType.keepalive), 0, &.{}, seq, s.agreed.mtu_width, flags, dir, &s.media_keys, buf, &out_len);
                    return out_len;
                }
            }
            return 0;
        },
        @backingInt(protocol.CtrlType.epoch_advance) => {
            if (body_len >= 1) {
                const next_epoch = body[0] & 0x0F;
                if (next_epoch == ((s.media_keys.current_epoch + 1) & 0x0F)) {
                    try keys.rotate(&s.media_keys, now_ns);
                }
            }
            return 0;
        },
        @backingInt(protocol.CtrlType.rekey_request) => {
            s.rekey_requested = true;
            return 0;
        },
        @backingInt(protocol.CtrlType.close) => {
            s.close_received = true;
            if (!s.close_sent) {
                if (out_reply) |buf| {
                    const reason: u8 = if (body_len >= 1) body[0] else 0;
                    const reason_buf = [1]u8{reason};
                    var out_len: usize = 0;
                    const seq = s.ctrl_seq_tx;
                    s.ctrl_seq_tx +%= 1;
                    s.close_sent = true;
                    media.encodeControl(@backingInt(protocol.CtrlType.close), 0, &reason_buf, seq, s.agreed.mtu_width, flags, dir, &s.media_keys, buf, &out_len) catch |err| {
                        s.zeroize();
                        return err;
                    };
                    s.zeroize();
                    return out_len;
                }
            }
            s.zeroize();
            return 0;
        },
        @backingInt(protocol.CtrlType.stats) => return error.Unsupported,
        // 8.9: ignore unknown control types after AEAD verification.
        else => return 0,
    }
}

/// Announces the next epoch to the peer using the current epoch key, then
/// rotates only if the announcement was encoded.
pub fn rotateEpoch(s: *Session, now_ns: u64, out_pkt: []u8) Status!usize {
    if (!s.mediaReady()) return error.State;
    if (!s.validTime(now_ns) or now_ns < s.media_keys.epoch_start_ns or
        now_ns > std.math.maxInt(u64) - s.media_keys.grace_ns)
    {
        return error.Invalid;
    }
    var next = s.media_keys;
    defer keys.zeroizeAll(&next);
    try keys.rotate(&next, now_ns);

    const epoch_byte = [1]u8{next.current_epoch};
    var out_len: usize = 0;
    try media.encodeControl(@backingInt(protocol.CtrlType.epoch_advance), 0, &epoch_byte, s.ctrl_seq_tx, s.agreed.mtu_width, txFlags(s), txDir(s), &s.media_keys, out_pkt, &out_len);

    next.session_pkt_count = s.media_keys.session_pkt_count;
    next.rehandshake_required = next.rehandshake_required or s.media_keys.rehandshake_required;
    keys.zeroizeAll(&s.media_keys);
    s.media_keys = next;
    s.ctrl_seq_tx +%= 1;
    s.last_tx_ns = now_ns;
    return out_len;
}

// ---------------------------------------------------------------------------
// Tests

const testing = std.testing;

test "HELLO encode and decode round trip" {
    var body: [40]u8 = undefined;
    for (&body, 0..) |*b, i| b.* = @intCast(i);
    var pkt: [protocol.hs_max_udp_payload]u8 = undefined;
    const len = try helloEncode(@backingInt(protocol.HsType.hello_init), 0xFF, &body, &pkt);
    try testing.expectEqual(@as(usize, 8 + 40), len);
    try testing.expectEqual(protocol.p2_magic[0], pkt[0]);
    try testing.expectEqual(@as(u8, 0x50), pkt[2]);
    try testing.expectEqual(@as(u8, 0), pkt[3]);
    try testing.expectEqual(@as(u8, protocol.hs_flag_cookie_present), pkt[5]); // reserved bits cleared

    const hello = try helloDecode(pkt[0..len]);
    try testing.expectEqual(@as(u8, @backingInt(protocol.HsType.hello_init)), hello.hs_type);
    try testing.expectEqual(@as(u8, protocol.hs_flag_cookie_present), hello.hs_flags);
    try testing.expectEqualSlices(u8, &body, hello.body);
}

test "HELLO decode rejects malformed datagrams" {
    var pkt: [16]u8 = undefined;
    _ = try helloEncode(@backingInt(protocol.HsType.hello_retry), 0, &.{}, &pkt);
    try testing.expectError(error.Invalid, helloDecode(pkt[0..7]));
    // Wrong magic.
    var bad = pkt;
    bad[0] = 'X';
    try testing.expectError(error.Invalid, helloDecode(&bad));
    // Wrong message type.
    bad = pkt;
    bad[2] = @as(u8, @backingInt(protocol.MsgType.control)) << 4;
    try testing.expectError(error.Invalid, helloDecode(&bad));
    // Length mismatch.
    try testing.expectError(error.Invalid, helloDecode(pkt[0..9]));
}

test "HELLO encode enforces the datagram bound and capacity" {
    const big = @as([protocol.hs_max_udp_payload]u8, @splat(0));
    var out: [protocol.hs_max_udp_payload]u8 = undefined;
    try testing.expectError(error.Invalid, helloEncode(1, 0, &big, &out));
    try testing.expectError(error.BufferTooSmall, helloEncode(1, 0, "abc", out[0..8]));
    try testing.expectEqual(@as(usize, 11), try helloEncode(1, 0, "abc", &out));
}

test "rotate epoch announces the next epoch and advances the schedule" {
    const session_mod = @import("session.zig");
    const noise = @import("noise.zig");

    const a = noise.testKeypairIncrement(0x10);
    const b = noise.testKeypairIncrement(0x30);
    var cfg = session_mod.Config{
        .is_initiator = true,
        .local_static = a,
        .peer_static = b.public,
        .local_params = .{
            .version = protocol.p3_version,
            .codec_profiles = 1,
            .width = 1920,
            .height = 1080,
            .fps_num = 60,
            .fps_den = 1,
            .strip_count = 1,
            .mtu_width = protocol.p2_default_mtu_width,
        },
    };
    var s = try session_mod.Session.create(&cfg);
    defer s.zeroize();
    // Not established: rotate is refused.
    var pkt: [512]u8 = undefined;
    try testing.expectError(error.State, rotateEpoch(&s, 1_000, &pkt));

    // Install a schedule directly to exercise the rotation path.
    const master = @as([32]u8, @splat(0x11));
    const salt = @as([32]u8, @splat(0x22));
    try keys.init(&s.media_keys, &master, &salt, 7, .aes_128_gcm, 0, 1_000);
    s.has_media_keys = true;
    s.state = .established;
    s.state_enter_ns = 1_000;
    s.last_rx_ns = 1_000;
    s.last_tx_ns = 1_000;
    s.last_retransmit_ns = 1_000;
    s.last_tick_ns = 1_000;
    s.agreed.mtu_width = protocol.p2_default_mtu_width;

    const len = try rotateEpoch(&s, 2_000, &pkt);
    try testing.expect(len > 0);
    try testing.expectEqual(@as(u8, 1), s.media_keys.current_epoch);
    var ctype: u8 = 0;
    var body: [1]u8 = undefined;
    try media.decodeControl(pkt[0..len], &s.media_keys, 0, 2_000, true, &ctype, null, &body, null, null);
    try testing.expectEqual(@backingInt(protocol.CtrlType.epoch_advance), ctype);
    try testing.expectEqual(@as(u8, 1), body[0]);

    // Backwards time is rejected.
    try testing.expectError(error.Invalid, rotateEpoch(&s, 1_500, &pkt));
}
