//! P2.1 audio receiver and lip-sync helper (specification 7.4).
//!
//! AUDIO datagrams reuse the 24-byte header: frame_id is the audio frame
//! sequence, pts_90khz the presentation time on the video clock, strip_id is
//! 0, mtu_width the fragment payload size, strip_size the total frame size
//! and codec_profile the audio codec. There is no XOR parity.
//!
//! The receiver verifies AEAD before touching state, reassembles fragments,
//! rejects duplicates and frames older than the next expected sequence, and
//! discards a partial frame when a newer sequence arrives (counted as lost).
//!
//! Ownership: the receiver is single-thread owned and allocates once in
//! `create`. Returned frame data is borrowed until the next ingest or
//! destroy.

const std = @import("std");
const types = @import("../types.zig");
const protocol = @import("../protocol.zig");
const keys = @import("keys.zig");
const wire = @import("wire.zig");

const Status = types.Status;

/// Bitmap over fragment indices 0..2046.
const Seen = struct {
    bits: [256]u8 = @splat(0),

    fn get(self: *const Seen, idx: u16) bool {
        return (self.bits[idx >> 3] & (@as(u8, 1) << @intCast(idx & 7))) != 0;
    }

    fn set(self: *Seen, idx: u16) void {
        self.bits[idx >> 3] |= @as(u8, 1) << @intCast(idx & 7);
    }

    fn clear(self: *Seen) void {
        self.bits = @splat(0);
    }
};

/// Cumulative delivery counters.
pub const Stats = struct {
    lost_frames: u64 = 0,
    delivered_frames: u64 = 0,
};

/// A completed audio frame; `data` borrows the receiver buffer.
pub const Completed = struct {
    seq: u32,
    pts: u32,
    codec: u8,
    data: []const u8,
};

/// Audio reassembly state (C `prism_p2_audio_rx`).
pub const AudioReceiver = struct {
    allocator: std.mem.Allocator,
    session_id: u32,
    require_auth: bool,
    has_next_seq: bool = false,
    next_seq: u32 = 0,
    active: bool = false,
    cur_seq: u32 = 0,
    cur_pts: u32 = 0,
    cur_codec: u8 = 0,
    cur_size: u32 = 0,
    cur_mtu: u16 = 0,
    cur_frags: u16 = 0,
    cur_received: u16 = 0,
    seen: Seen = .{},
    buf: []u8,
    lost_frames: u64 = 0,
    delivered_frames: u64 = 0,
};

/// Allocate an audio receiver with a `max_frame_bytes` reassembly buffer.
/// `max_frame_bytes` must be 1..2046*8932. Returns OutOfMemory on allocation
/// failure.
pub fn create(allocator: std.mem.Allocator, session_id: u32, require_auth: bool, max_frame_bytes: usize) Status!*AudioReceiver {
    if (max_frame_bytes == 0 or max_frame_bytes > @as(usize, protocol.p2_max_frags) * protocol.p2_max_mtu_width) {
        return error.Invalid;
    }
    const self = try allocator.create(AudioReceiver);
    errdefer allocator.destroy(self);
    const buf = try allocator.alloc(u8, max_frame_bytes);
    self.* = .{
        .allocator = allocator,
        .session_id = session_id,
        .require_auth = require_auth,
        .buf = buf,
    };
    return self;
}

/// Free the receiver. Accepts null.
pub fn destroy(self: ?*AudioReceiver) void {
    const arx = self orelse return;
    arx.allocator.free(arx.buf);
    arx.buf = &.{};
    arx.allocator.destroy(arx);
}

/// Read the delivery counters.
pub fn getStats(self: *const AudioReceiver, out: *Stats) Status!void {
    out.* = .{ .lost_frames = self.lost_frames, .delivered_frames = self.delivered_frames };
}

/// Ingest one AUDIO datagram. Returns null while waiting for more fragments
/// (or when the datagram is a duplicate or older than the next expected
/// sequence) and the completed frame when reassembly finishes. Errors leave
/// the state unchanged: AEAD and metadata are checked before any mutation.
pub fn ingest(self: *AudioReceiver, pkt: []const u8, ks: ?*const keys.MediaContext, now_ns: u64) Status!?Completed {
    var scratch: [wire.max_mtu_width]u8 = undefined;
    var hdr: wire.Header = .{};
    var pay_len: usize = 0;
    // AEAD-first verification before touching audio state.
    try wire.openPacket(pkt, ks, 0, now_ns, self.require_auth, &hdr, &scratch, &pay_len);
    if (hdr.msg_type != @backingInt(protocol.MsgType.audio) or hdr.session_id != self.session_id) {
        return error.Invalid;
    }
    if (hdr.strip_id != 0 or hdr.strip_size == 0 or hdr.strip_size > self.buf.len) {
        return error.Invalid;
    }
    const n = wire.fragCount(hdr.strip_size, hdr.mtu_width);
    if (n == 0 or hdr.frag_idx >= n) return error.Invalid;
    const off: u32 = @as(u32, hdr.frag_idx) * @as(u32, hdr.mtu_width);
    const rem: u32 = hdr.strip_size - off;
    const expected: usize = @min(@as(usize, hdr.mtu_width), @as(usize, rem));
    if (pay_len != expected) return error.Invalid;

    if (self.has_next_seq and types.frameDiff(hdr.frame_id, self.next_seq) < 0) {
        return null; // older than next expected sequence
    }
    if (self.active and hdr.frame_id != self.cur_seq) {
        if (types.frameDiff(hdr.frame_id, self.cur_seq) > 0) {
            self.lost_frames += 1;
            self.active = false;
        } else {
            return null;
        }
    }
    if (!self.active) {
        self.active = true;
        self.cur_seq = hdr.frame_id;
        self.cur_pts = hdr.pts_90khz;
        self.cur_codec = hdr.codec_profile;
        self.cur_size = hdr.strip_size;
        self.cur_mtu = hdr.mtu_width;
        self.cur_frags = n;
        self.cur_received = 0;
        self.seen.clear();
    }
    if (hdr.strip_size != self.cur_size or hdr.mtu_width != self.cur_mtu or
        hdr.pts_90khz != self.cur_pts or hdr.codec_profile != self.cur_codec)
    {
        return error.Invalid;
    }
    if (self.seen.get(hdr.frag_idx)) return null;
    @memcpy(self.buf[off..][0..pay_len], scratch[0..pay_len]);
    self.seen.set(hdr.frag_idx);
    self.cur_received += 1;

    if (self.cur_received < self.cur_frags) return null;
    self.active = false;
    self.has_next_seq = true;
    self.next_seq = self.cur_seq +% 1;
    self.delivered_frames += 1;
    return .{
        .seq = self.cur_seq,
        .pts = self.cur_pts,
        .codec = self.cur_codec,
        .data = self.buf[0..self.cur_size],
    };
}

/// Lip-sync action (7.4).
pub const LipSyncAction = enum(u8) {
    play = 0,
    hold = 1,
    drop = 2,
};

/// Decide lip sync from a signed offset (audio_pts - video_pts, positive
/// means audio ahead): hold when ahead of target, drop when behind, else
/// play. A negative tolerance is clamped to zero.
pub fn lipSyncDecide(offset_ticks: i32, target_ticks: i32, tolerance_ticks: i32) LipSyncAction {
    const diff: i64 = @as(i64, offset_ticks) - @as(i64, target_ticks);
    const tolerance: i64 = if (tolerance_ticks < 0) 0 else tolerance_ticks;
    if (diff > tolerance) return .hold; // audio ahead of target
    if (diff < -tolerance) return .drop; // audio behind target
    return .play;
}

// ---------------------------------------------------------------------------
// Tests

const testing = std.testing;
const crypto = @import("../crypto.zig");

fn initTestKeys(ks: *keys.MediaContext, sid: u32) void {
    var master: [32]u8 = undefined;
    var salt: [32]u8 = undefined;
    for (0..32) |i| {
        master[i] = @intCast(i + 1);
        salt[i] = @intCast(0xA0 + i);
    }
    keys.init(ks, &master, &salt, sid, .chacha20_poly1305, 0, 0) catch unreachable;
}

test "factory bounds and null destroy" {
    var stats: Stats = .{ .lost_frames = 1, .delivered_frames = 1 };
    const arx = try create(testing.allocator, 7, false, 512);
    try getStats(arx, &stats);
    try testing.expectEqual(@as(u64, 0), stats.lost_frames);
    try testing.expectEqual(@as(u64, 0), stats.delivered_frames);
    destroy(arx);

    try testing.expectError(error.Invalid, create(testing.allocator, 7, false, 0));
    try testing.expectError(error.Invalid, create(testing.allocator, 7, false, @as(usize, protocol.p2_max_frags) * protocol.p2_max_mtu_width + 1));
    destroy(null);
}

test "fragment metadata must be consistent across a frame" {
    const arx = try create(testing.allocator, 7, false, 512);
    defer destroy(arx);
    const payload: [256]u8 = @splat(0);
    var packet: [512]u8 = undefined;
    var len: usize = 0;
    var hdr: wire.Header = .{
        .msg_type = @backingInt(protocol.MsgType.audio),
        .session_id = 7,
        .frame_id = 1,
        .pts_90khz = 900,
        .strip_size = 512,
        .mtu_width = 256,
    };
    try wire.sealPacket(&hdr, null, 0, &payload, &packet, &len);
    try testing.expectEqual(@as(?Completed, null), try ingest(arx, packet[0..len], null, 0));
    // Fragment 1 with a different PTS is rejected.
    hdr.frag_idx = 1;
    hdr.pts_90khz += 1;
    try wire.sealPacket(&hdr, null, 0, &payload, &packet, &len);
    try testing.expectError(error.Invalid, ingest(arx, packet[0..len], null, 0));
    // The matching fragment completes the frame.
    hdr.pts_90khz -= 1;
    try wire.sealPacket(&hdr, null, 0, &payload, &packet, &len);
    const done = (try ingest(arx, packet[0..len], null, 0)).?;
    try testing.expectEqual(@as(u32, 1), done.seq);
    try testing.expectEqual(@as(u32, 900), done.pts);
    try testing.expectEqual(@as(usize, 512), done.data.len);
}

test "partial frame is discarded and counted lost when a newer sequence arrives" {
    var ks: keys.MediaContext = undefined;
    initTestKeys(&ks, 0x7777_7777);
    defer keys.zeroizeAll(&ks);
    const arx = try create(testing.allocator, 0x7777_7777, true, 4096);
    defer destroy(arx);

    var apay: [600]u8 = undefined;
    for (0..apay.len) |i| apay[i] = @intCast(i & 0xFF);
    var hdr: wire.Header = .{
        .msg_type = @backingInt(protocol.MsgType.audio),
        .flags = protocol.Flags.auth | protocol.Flags.encrypted,
        .codec_profile = @backingInt(protocol.AudioCodec.lpcm16),
        .session_id = 0x7777_7777,
        .frame_id = 1,
        .pts_90khz = 1920,
        .strip_id = 0,
        .frag_idx = 0,
        .mtu_width = 300,
        .strip_size = 600,
    };
    var apkt: [1024]u8 = undefined;
    var aplen: usize = 0;
    try wire.sealPacket(&hdr, &ks, 0, apay[0..300], &apkt, &aplen);
    try testing.expectEqual(@as(?Completed, null), try ingest(arx, apkt[0..aplen], &ks, std.time.ns_per_s));

    hdr.frame_id = 2;
    hdr.mtu_width = 600;
    try wire.sealPacket(&hdr, &ks, 0, &apay, &apkt, &aplen);
    const done = (try ingest(arx, apkt[0..aplen], &ks, std.time.ns_per_s)).?;
    try testing.expectEqual(@as(u32, 2), done.seq);
    try testing.expectEqualSlices(u8, &apay, done.data);

    var stats: Stats = .{};
    try getStats(arx, &stats);
    try testing.expectEqual(@as(u64, 1), stats.lost_frames);
    try testing.expectEqual(@as(u64, 1), stats.delivered_frames);
}

test "duplicates and old sequences are dropped silently" {
    const arx = try create(testing.allocator, 7, false, 512);
    defer destroy(arx);
    const payload: [256]u8 = @splat(1);
    var packet: [512]u8 = undefined;
    var len: usize = 0;
    var hdr: wire.Header = .{
        .msg_type = @backingInt(protocol.MsgType.audio),
        .session_id = 7,
        .frame_id = 5,
        .strip_size = 256,
        .mtu_width = 256,
    };
    try wire.sealPacket(&hdr, null, 0, &payload, &packet, &len);
    try testing.expect((try ingest(arx, packet[0..len], null, 0)) != null);
    // Same frame again: older than the next expected sequence.
    try testing.expectEqual(@as(?Completed, null), try ingest(arx, packet[0..len], null, 0));
    // Duplicate fragment inside an active frame.
    hdr.frame_id = 6;
    hdr.strip_size = 512;
    try wire.sealPacket(&hdr, null, 0, &payload, &packet, &len);
    try testing.expectEqual(@as(?Completed, null), try ingest(arx, packet[0..len], null, 0));
    try testing.expectEqual(@as(?Completed, null), try ingest(arx, packet[0..len], null, 0));
}

test "malformed audio datagrams are rejected" {
    const arx = try create(testing.allocator, 7, false, 512);
    defer destroy(arx);
    const payload: [256]u8 = @splat(0);
    var packet: [512]u8 = undefined;
    var len: usize = 0;
    var hdr: wire.Header = .{
        .msg_type = @backingInt(protocol.MsgType.audio),
        .session_id = 7,
        .frame_id = 1,
        .strip_size = 512,
        .mtu_width = 256,
    };
    try wire.sealPacket(&hdr, null, 0, &payload, &packet, &len);
    // Truncated packet.
    try testing.expectError(error.Invalid, ingest(arx, packet[0 .. len - 1], null, 0));
    // Wrong session.
    const other = try create(testing.allocator, 8, false, 512);
    defer destroy(other);
    try testing.expectError(error.Invalid, ingest(other, packet[0..len], null, 0));
    // Strip id must be 0.
    hdr.strip_id = 1;
    try wire.sealPacket(&hdr, null, 0, &payload, &packet, &len);
    try testing.expectError(error.Invalid, ingest(arx, packet[0..len], null, 0));
    hdr.strip_id = 0;
    // Zero strip size.
    hdr.strip_size = 0;
    try wire.sealPacket(&hdr, null, 0, &payload, &packet, &len);
    try testing.expectError(error.Invalid, ingest(arx, packet[0..len], null, 0));
    // Frag index beyond the fragment count.
    hdr.strip_size = 256;
    hdr.frag_idx = 1;
    try wire.sealPacket(&hdr, null, 0, &payload, &packet, &len);
    try testing.expectError(error.Invalid, ingest(arx, packet[0..len], null, 0));
}

test "require_auth rejects unauthenticated audio" {
    const arx = try create(testing.allocator, 7, true, 512);
    defer destroy(arx);
    const payload: [256]u8 = @splat(0);
    var packet: [512]u8 = undefined;
    var len: usize = 0;
    const hdr: wire.Header = .{
        .msg_type = @backingInt(protocol.MsgType.audio),
        .session_id = 7,
        .frame_id = 1,
        .strip_size = 256,
        .mtu_width = 256,
    };
    try wire.sealPacket(&hdr, null, 0, &payload, &packet, &len);
    try testing.expectError(error.P2_Auth, ingest(arx, packet[0..len], null, 0));
}

test "lip sync decisions and extreme offsets" {
    try testing.expectEqual(LipSyncAction.hold, lipSyncDecide(500, 0, 200));
    try testing.expectEqual(LipSyncAction.drop, lipSyncDecide(-500, 0, 200));
    try testing.expectEqual(LipSyncAction.play, lipSyncDecide(100, 0, 200));
    try testing.expectEqual(LipSyncAction.play, lipSyncDecide(200, 0, 200));
    try testing.expectEqual(LipSyncAction.play, lipSyncDecide(-200, 0, 200));
    // Negative tolerance is clamped to zero: any offset decides.
    try testing.expectEqual(LipSyncAction.hold, lipSyncDecide(1, 0, -5));
    try testing.expectEqual(LipSyncAction.drop, lipSyncDecide(-1, 0, -5));
    try testing.expectEqual(LipSyncAction.play, lipSyncDecide(0, 0, -5));
    // No 32-bit overflow in the difference.
    try testing.expectEqual(LipSyncAction.hold, lipSyncDecide(std.math.maxInt(i32), std.math.minInt(i32), 1));
    try testing.expectEqual(LipSyncAction.drop, lipSyncDecide(std.math.minInt(i32), std.math.maxInt(i32), 1));
}
