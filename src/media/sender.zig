//! P2.1 sender packetizer and LPT strip scheduler (specification 7.2, 7.9,
//! 9.1, 9.2, 9.4).
//!
//! Each strip is fragmented into `ceil(S/W)` DATA datagrams followed
//! immediately by one strip-local XOR PARITY datagram at `frag_idx = N`.
//! A frame sends strip 0 first, then the remaining strips sorted by
//! descending estimated decode time (longest processing time first).
//!
//! Ownership: `Strip.data` is borrowed for the call that sends it. The emit
//! callback receives each sealed datagram borrowed for the call only.

const std = @import("std");
const types = @import("../types.zig");
const protocol = @import("../protocol.zig");
const keys = @import("keys.zig");
const wire = @import("wire.zig");

const Status = types.Status;

/// One encoded strip to transmit. `est_decode_us` is the prior-picture
/// decode time used as the LPT key.
pub const Strip = struct {
    strip_id: u8 = 0,
    data: []const u8 = &.{},
    is_idr: bool = false,
    est_decode_us: u32 = 0,
};

/// Sender configuration. `flags` may contain only AUTH, ENCRYPTED and IDR;
/// ENCRYPTED requires AUTH.
pub const Config = struct {
    session_id: u32 = 0,
    profile: u8 = 0,
    strip_count: u8 = 1,
    mtu_width: u16 = protocol.p2_default_mtu_width,
    flags: u8 = 0,
    use_lpt: bool = false,
};

/// Emits one sealed datagram; returns Status on failure.
pub const EmitFn = *const fn (user: ?*anyopaque, pkt: []const u8) Status!void;

fn validConfig(cfg: *const Config) bool {
    return cfg.strip_count > 0 and cfg.strip_count <= protocol.p2_max_strips and
        cfg.profile <= @backingInt(protocol.CodecProfile.l2) and
        cfg.mtu_width >= protocol.p2_min_mtu_width and
        cfg.mtu_width <= protocol.p2_max_mtu_width and
        (cfg.flags & ~(protocol.Flags.auth | protocol.Flags.encrypted)) == 0 and
        ((cfg.flags & protocol.Flags.encrypted) == 0 or (cfg.flags & protocol.Flags.auth) != 0);
}

fn validStrip(cfg: *const Config, strip: *const Strip) bool {
    return strip.strip_id < cfg.strip_count and
        wire.fragCount(@intCast(strip.data.len), cfg.mtu_width) != 0;
}

/// Send all fragments of one strip plus its XOR parity, in order.
pub fn sendStrip(
    cfg: *const Config,
    ks: ?*keys.MediaContext,
    frame_id: u32,
    pts_90khz: u32,
    strip: *const Strip,
    is_last_strip: bool,
    emit: EmitFn,
    user: ?*anyopaque,
) Status!void {
    if (!validConfig(cfg) or !validStrip(cfg, strip)) return error.Invalid;
    const strip_size: u32 = @intCast(strip.data.len);
    const n = wire.fragCount(strip_size, cfg.mtu_width);
    if (n == 0) return error.Invalid;

    var flags = cfg.flags;
    if (strip.is_idr) flags |= protocol.Flags.idr;
    if (is_last_strip) flags |= protocol.Flags.last_strip;

    var pkt: [wire.max_packet]u8 = undefined;
    const parity_len: usize = @min(@as(usize, cfg.mtu_width), strip.data.len);
    var parity: [wire.max_mtu_width]u8 = @splat(0);

    var i: u16 = 0;
    while (i < n) : (i += 1) {
        const off: u32 = @as(u32, i) * @as(u32, cfg.mtu_width);
        const rem: u32 = strip_size - off;
        const pay_len: usize = @min(@as(usize, cfg.mtu_width), @as(usize, rem));
        const src = strip.data[off..][0..pay_len];

        const xor_len = @min(pay_len, parity_len);
        for (0..xor_len) |j| parity[j] ^= src[j];

        const hdr: wire.Header = .{
            .msg_type = @backingInt(protocol.MsgType.data),
            .flags = flags,
            .codec_profile = cfg.profile,
            .key_epoch = if (ks) |k| k.current_epoch else 0,
            .session_id = cfg.session_id,
            .frame_id = frame_id,
            .pts_90khz = pts_90khz,
            .strip_id = strip.strip_id,
            .frag_idx = i,
            .mtu_width = cfg.mtu_width,
            .strip_size = strip_size,
        };
        var pkt_len: usize = 0;
        try wire.sealPacket(&hdr, ks, 0, src, &pkt, &pkt_len);
        try emit(user, pkt[0..pkt_len]);
    }

    // Strip-local XOR parity (frag_idx = N).
    const phdr: wire.Header = .{
        .msg_type = @backingInt(protocol.MsgType.parity),
        .flags = flags,
        .codec_profile = cfg.profile,
        .key_epoch = if (ks) |k| k.current_epoch else 0,
        .session_id = cfg.session_id,
        .frame_id = frame_id,
        .pts_90khz = pts_90khz,
        .strip_id = strip.strip_id,
        .frag_idx = n,
        .mtu_width = cfg.mtu_width,
        .strip_size = strip_size,
    };
    var pkt_len: usize = 0;
    try wire.sealPacket(&phdr, ks, 0, parity[0..parity_len], &pkt, &pkt_len);
    try emit(user, pkt[0..pkt_len]);
}

/// Send a whole frame: strip 0 first, the rest in LPT order when enabled,
/// each strip followed immediately by its parity. `strips.len` must equal
/// the configured strip count and every strip id must appear once.
pub fn sendFrame(
    cfg: *const Config,
    ks: ?*keys.MediaContext,
    frame_id: u32,
    pts_90khz: u32,
    strips: []const Strip,
    emit: EmitFn,
    user: ?*anyopaque,
) Status!void {
    if (!validConfig(cfg) or strips.len != cfg.strip_count) return error.Invalid;
    var seen: u32 = 0;
    for (strips) |*s| {
        if (!validStrip(cfg, s)) return error.Invalid;
        const bit = @as(u32, 1) << @intCast(s.strip_id);
        if ((seen & bit) != 0) return error.Invalid;
        seen |= bit;
    }

    var order: [wire.max_strips]usize = undefined;
    var top_pos: usize = strips.len;
    for (0..strips.len) |i| {
        order[i] = i;
        if (strips[i].strip_id == 0) top_pos = i;
    }
    // 9.1: the top strip (strip 0) is always sent first.
    if (top_pos < strips.len and top_pos != 0) {
        const tmp = order[0];
        order[0] = order[top_pos];
        order[top_pos] = tmp;
    }

    // 9.2: sort the remaining strips by descending estimated decode time.
    const start: usize = if (top_pos < strips.len) 1 else 0;
    if (cfg.use_lpt and strips.len > start + 1) {
        var i = start + 1;
        while (i < strips.len) : (i += 1) {
            const key = order[i];
            const key_t = strips[key].est_decode_us;
            var j = i;
            while (j > start and strips[order[j - 1]].est_decode_us < key_t) : (j -= 1) {
                order[j] = order[j - 1];
            }
            order[j] = key;
        }
    }

    for (0..strips.len) |i| {
        const is_last = i + 1 == strips.len;
        try sendStrip(cfg, ks, frame_id, pts_90khz, &strips[order[i]], is_last, emit, user);
    }
}

// ---------------------------------------------------------------------------
// Tests

const testing = std.testing;

const Capture = struct {
    count: usize = 0,
    parity_ids: [16]u8 = @splat(0),
    parity_n: usize = 0,
    data_ids: [64]u8 = @splat(0),
    data_n: usize = 0,

    fn emit(user: ?*anyopaque, pkt: []const u8) Status!void {
        const self: *Capture = @ptrCast(@alignCast(user.?));
        self.count += 1;
        const hdr = try wire.headerDecode(pkt);
        if (hdr.msg_type == @backingInt(protocol.MsgType.parity)) {
            if (self.parity_n < self.parity_ids.len) {
                self.parity_ids[self.parity_n] = hdr.strip_id;
                self.parity_n += 1;
            }
        } else if (hdr.msg_type == @backingInt(protocol.MsgType.data)) {
            if (self.data_n < self.data_ids.len) {
                self.data_ids[self.data_n] = hdr.strip_id;
                self.data_n += 1;
            }
        }
        return;
    }
};

fn initTestKeys(ks: *keys.MediaContext, sid: u32) void {
    var master: [32]u8 = undefined;
    var salt: [32]u8 = undefined;
    for (0..32) |i| {
        master[i] = @intCast(i + 1);
        salt[i] = @intCast(0xA0 + i);
    }
    keys.init(ks, &master, &salt, sid, .aes_128_gcm, 0, 0) catch unreachable;
}

test "LPT orders strip 0 first then descending decode time" {
    var ks: keys.MediaContext = undefined;
    initTestKeys(&ks, 99);
    defer keys.zeroizeAll(&ks);
    const buf: [300]u8 = @splat(0);
    const strips = [_]Strip{
        .{ .strip_id = 0, .data = &buf, .est_decode_us = 10 },
        .{ .strip_id = 1, .data = &buf, .est_decode_us = 200 },
        .{ .strip_id = 2, .data = &buf, .est_decode_us = 900 },
        .{ .strip_id = 3, .data = &buf, .est_decode_us = 500 },
    };
    const cfg: Config = .{
        .session_id = 99,
        .profile = @backingInt(protocol.CodecProfile.t4),
        .strip_count = 4,
        .mtu_width = 1390,
        .flags = protocol.Flags.auth | protocol.Flags.encrypted,
        .use_lpt = true,
    };
    var cap: Capture = .{};
    try sendFrame(&cfg, &ks, 0, 0, &strips, Capture.emit, &cap);
    try testing.expectEqual(@as(usize, 4), cap.parity_n);
    try testing.expectEqual(@as(u8, 0), cap.parity_ids[0]); // top strip first
    try testing.expectEqual(@as(u8, 2), cap.parity_ids[1]); // longest decode next
    try testing.expectEqual(@as(u8, 3), cap.parity_ids[2]);
    try testing.expectEqual(@as(u8, 1), cap.parity_ids[3]);
}

test "fragmentation and parity indices" {
    var ks: keys.MediaContext = undefined;
    initTestKeys(&ks, 3);
    defer keys.zeroizeAll(&ks);
    const data: [300]u8 = @splat(0x5A);
    const strip: Strip = .{ .strip_id = 1, .data = &data, .is_idr = true };
    const cfg: Config = .{ .session_id = 3, .mtu_width = 256, .strip_count = 2, .flags = protocol.Flags.auth, .profile = 0 };

    const Frag = struct {
        var idx: [8]u16 = undefined;
        var types_seen: [8]u8 = undefined;
        var n: usize = 0;
        var last_flags: u8 = 0;
        fn emit(user: ?*anyopaque, pkt: []const u8) Status!void {
            _ = user;
            const h = try wire.headerDecode(pkt);
            idx[n] = h.frag_idx;
            types_seen[n] = h.msg_type;
            last_flags = h.flags;
            n += 1;
        }
    };
    Frag.n = 0;
    try sendStrip(&cfg, &ks, 1, 2, &strip, true, Frag.emit, null);
    // ceil(300/256) = 2 fragments + 1 parity.
    try testing.expectEqual(@as(usize, 3), Frag.n);
    try testing.expectEqual(@as(u16, 0), Frag.idx[0]);
    try testing.expectEqual(@as(u16, 1), Frag.idx[1]);
    try testing.expectEqual(@as(u16, 2), Frag.idx[2]);
    try testing.expectEqual(@as(u8, @backingInt(protocol.MsgType.parity)), Frag.types_seen[2]);
    try testing.expect((Frag.last_flags & protocol.Flags.idr) != 0);
    try testing.expect((Frag.last_flags & protocol.Flags.last_strip) != 0);
}

test "frame validation happens before any emit" {
    const data: [10]u8 = @splat(0);
    var strips = [_]Strip{
        .{ .strip_id = 0, .data = &data },
        .{ .strip_id = 1, .data = &.{} }, // empty strip is invalid
    };
    const cfg: Config = .{ .session_id = 7, .profile = 0, .strip_count = 2, .mtu_width = 256 };
    var cap: Capture = .{};
    try testing.expectError(error.Invalid, sendFrame(&cfg, null, 0, 0, &strips, Capture.emit, &cap));
    try testing.expectEqual(@as(usize, 0), cap.count);

    strips[1] = .{ .strip_id = 0, .data = &data }; // duplicate strip id
    try testing.expectError(error.Invalid, sendFrame(&cfg, null, 0, 0, &strips, Capture.emit, &cap));
    try testing.expectEqual(@as(usize, 0), cap.count);
}

test "invalid configuration and strip count mismatch" {
    const data: [10]u8 = @splat(0);
    const strips = [_]Strip{.{ .strip_id = 0, .data = &data }};
    var cap: Capture = .{};
    // mtu below the minimum
    try testing.expectError(error.Invalid, sendFrame(&.{ .mtu_width = 255 }, null, 0, 0, &strips, Capture.emit, &cap));
    // ENCRYPTED without AUTH
    try testing.expectError(error.Invalid, sendFrame(&.{ .flags = protocol.Flags.encrypted }, null, 0, 0, &strips, Capture.emit, &cap));
    // strip_count disagrees with the slice length
    try testing.expectError(error.Invalid, sendFrame(&.{ .strip_count = 2 }, null, 0, 0, &strips, Capture.emit, &cap));
    // strip_id out of range
    const bad = [_]Strip{.{ .strip_id = 1, .data = &data }};
    try testing.expectError(error.Invalid, sendFrame(&.{}, null, 0, 0, &bad, Capture.emit, &cap));
    try testing.expectEqual(@as(usize, 0), cap.count);
}

test "emit failure aborts the frame" {
    const Failing = struct {
        var calls: usize = 0;
        fn emit(user: ?*anyopaque, pkt: []const u8) Status!void {
            _ = user;
            _ = pkt;
            calls += 1;
            return error.Io;
        }
    };
    const data: [10]u8 = @splat(0);
    const strips = [_]Strip{.{ .strip_id = 0, .data = &data }};
    Failing.calls = 0;
    try testing.expectError(error.Io, sendFrame(&.{}, null, 0, 0, &strips, Failing.emit, null));
    try testing.expectEqual(@as(usize, 1), Failing.calls);
}

test "no LPT keeps strip order after strip 0" {
    const buf: [8]u8 = @splat(0);
    const strips = [_]Strip{
        .{ .strip_id = 2, .data = &buf, .est_decode_us = 1 },
        .{ .strip_id = 0, .data = &buf, .est_decode_us = 5 },
        .{ .strip_id = 1, .data = &buf, .est_decode_us = 9 },
    };
    const cfg: Config = .{ .strip_count = 3, .use_lpt = false };
    var cap: Capture = .{};
    try sendFrame(&cfg, null, 1, 0, &strips, Capture.emit, &cap);
    try testing.expectEqual(@as(u8, 0), cap.parity_ids[0]);
    try testing.expectEqual(@as(u8, 2), cap.parity_ids[1]);
    try testing.expectEqual(@as(u8, 1), cap.parity_ids[2]);
}
