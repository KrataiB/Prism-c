//! P1 receiver (specification section 5.4-5.5): per-strip reassembly with
//! inline or caller-supplied (direct) storage, exact-once completion, and
//! wait/bad results.
//!
//! Ported from src/p1/receiver.c.
//!
//! Ownership: `Receiver` allocates in `init` and releases everything in
//! `deinit`. With a null reserve the receiver owns one inline buffer per
//! strip. With a reserve callback the caller owns each reserved span until
//! the strip completes or the receiver resets, and releases it itself; the
//! receiver never frees caller-owned buffers. A `StripOut.data` span is
//! borrowed until the next reset or deinit (inline), or until the caller
//! releases its direct buffer (direct).
//!
//! Threading: a receiver is single-thread-owned; no method takes locks.

const std = @import("std");
const protocol = @import("../protocol.zig");
const types = @import("../types.zig");
const wire = @import("wire.zig");

pub const Status = types.Status;

pub const max_strips: u8 = wire.max_strips;
pub const max_strip_size: u32 = wire.max_strip_size;
pub const max_payload: usize = wire.max_payload;
pub const header_size: usize = wire.header_size;
pub const max_packet: usize = wire.max_packet;

/// Outcome of feeding one packet (matches the C enum values WAIT=0,
/// COMPLETE=1, BAD=-1).
pub const Result = enum(i8) {
    wait = 0,
    complete = 1,
    bad = -1,
};

/// One completed strip. `data` is borrowed as described in the module doc.
pub const StripOut = struct {
    strip_id: u8,
    picture_num: u32,
    data: []const u8,
    repaired: bool,
};

/// Reserve callback for direct reassembly (5.5). Returns a writable span of
/// at least `min_size` bytes for the strip, or null. The span must stay valid
/// until the strip completes or the receiver resets.
pub const ReserveFn = *const fn (user: *anyopaque, strip_id: u8, min_size: usize) ?[]u8;

const StripState = struct {
    active: bool = false,
    complete: bool = false,
    has_parity: bool = false,
    uses_direct: bool = false,
    frag_count: u8 = 0,
    received: u8 = 0,
    strip_size: u32 = 0,
    direct_cap: usize = 0,
    direct_buf: ?[]u8 = null,
    seen: [32]u8 = @splat(0),
    parity: [max_payload]u8 = @splat(0),
    inline_buf: ?[]u8 = null,

    fn seenGet(self: *const StripState, idx: u8) bool {
        return (self.seen[idx >> 3] & (@as(u8, 1) << @intCast(idx & 7))) != 0;
    }

    fn seenSet(self: *StripState, idx: u8) void {
        self.seen[idx >> 3] |= @as(u8, 1) << @intCast(idx & 7);
    }
};

pub const Receiver = struct {
    picture_num: u32 = 0,
    reserve: ?ReserveFn = null,
    reserve_user: ?*anyopaque = null,
    storage: ?[]u8 = null,
    strips: [max_strips]StripState = @splat(.{}),

    /// Creates a receiver. With a null reserve the receiver allocates inline
    /// storage; otherwise it copies the callback and keeps `user` borrowed.
    /// On failure nothing is allocated.
    pub fn init(allocator: std.mem.Allocator, reserve: ?ReserveFn, user: ?*anyopaque) Status!*Receiver {
        const self = try allocator.create(Receiver);
        errdefer allocator.destroy(self);
        self.* = .{};
        self.reserve = reserve;
        self.reserve_user = user;
        if (reserve == null) {
            const storage = try allocator.alloc(u8, @as(usize, max_strips) * max_strip_size);
            errdefer allocator.free(storage);
            self.storage = storage;
            for (0..max_strips) |i| {
                self.strips[i].inline_buf = storage[i * max_strip_size ..][0..max_strip_size];
            }
        }
        return self;
    }

    /// Releases owned storage. Caller-owned reserve spans are not freed here.
    pub fn deinit(self: *Receiver, allocator: std.mem.Allocator) void {
        if (self.storage) |s| allocator.free(s);
        allocator.destroy(self);
    }

    /// Resets per-picture state before every picture, abandoning incomplete
    /// strips. Caller-owned spans of abandoned strips are the caller's to
    /// release (5.5).
    pub fn reset(self: *Receiver, picture_num: u32) void {
        self.picture_num = picture_num;
        for (&self.strips) |*s| {
            s.* = .{ .inline_buf = s.inline_buf };
        }
    }

    /// Feeds one borrowed packet. On .complete writes the strip to `out`;
    /// .wait and .bad leave `out` untouched (5.4). A late duplicate after
    /// completion returns .wait and never overwrites published bytes.
    pub fn feed(self: *Receiver, pkt: []const u8, out: *StripOut) Result {
        if (pkt.len < header_size or pkt.len > max_packet) return .bad;
        const h = wire.parseHeader(pkt) orelse return .bad;
        const pay_len = pkt.len - header_size;

        if (h.strip_id >= max_strips or h.picture_num != self.picture_num) return .bad;
        const n = wire.fragCount(h.strip_size);
        if (n == 0 or h.frag_idx > n) return .bad;
        if (pay_len != wire.payloadLen(h.strip_size, h.frag_idx)) return .bad;

        const is_parity = h.frag_idx == n;
        const s = &self.strips[h.strip_id];

        if (s.active and s.strip_size != h.strip_size) return .bad;
        if (s.complete) return .wait;
        if (s.active and s.seenGet(h.frag_idx)) return .wait;

        if (!s.active) {
            // 5.5: the reserve callback runs on the first validated fragment,
            // which may be the parity datagram.
            if (self.reserve) |reserve| {
                const need = @as(usize, n) * max_payload;
                const buf = reserve(self.reserve_user.?, h.strip_id, need) orelse return .bad;
                if (buf.len < need) return .bad;
                s.direct_buf = buf;
                s.direct_cap = need;
                s.uses_direct = true;
            } else {
                s.direct_buf = null;
                s.direct_cap = 0;
                s.uses_direct = false;
            }
            s.active = true;
            s.frag_count = n;
            s.strip_size = h.strip_size;
        }

        const dest_base = if (s.uses_direct) s.direct_buf.? else s.inline_buf.?;
        const pay = pkt[header_size..];

        if (is_parity) {
            @memcpy(s.parity[0..pay_len], pay);
            s.has_parity = true;
        } else {
            const offset = @as(usize, h.frag_idx) * max_payload;
            @memcpy(dest_base[offset..][0..pay_len], pay);
        }
        s.seenSet(h.frag_idx);
        s.received += 1;

        if (s.received < s.frag_count) return .wait;

        var repaired = false;
        if (s.has_parity) {
            var missing: u8 = 0;
            var found = false;
            for (0..s.frag_count) |i| {
                const idx: u8 = @intCast(i);
                if (!s.seenGet(idx)) {
                    missing = idx;
                    found = true;
                    break;
                }
            }
            if (found) {
                const parity_len = @min(@as(usize, s.strip_size), max_payload);
                const miss_off = @as(usize, missing) * max_payload;
                const miss_len = @min(@as(usize, s.strip_size - miss_off), max_payload);
                const miss_dst = dest_base[miss_off..][0..miss_len];
                @memcpy(miss_dst, s.parity[0..miss_len]);
                for (0..s.frag_count) |i| {
                    const idx: u8 = @intCast(i);
                    if (idx == missing) continue;
                    const off = @as(usize, idx) * max_payload;
                    const rem = @as(usize, s.strip_size - off);
                    const chunk = @min(@min(rem, parity_len), miss_len);
                    for (miss_dst[0..chunk], dest_base[off..][0..chunk]) |*d, src| d.* ^= src;
                }
                repaired = true;
            }
        }

        s.complete = true;
        out.* = .{
            .strip_id = h.strip_id,
            .picture_num = self.picture_num,
            .data = dest_base[0..s.strip_size],
            .repaired = repaired,
        };
        return .complete;
    }
};

// ---------------------------------------------------------------------------
// Tests: ported from tests/unit/test_p1.c.

fn fillPattern(buf: []u8, seed: u8) void {
    for (buf, 0..) |*b, i| b.* = @truncate(i *% 37 +% @as(usize, seed) *% 13);
}

const testing = std.testing;

test "p1 lifecycle and picture-number wrap" {
    var rx = try Receiver.init(testing.allocator, null, null);
    defer rx.deinit(testing.allocator);
    var pkt: [32]u8 = undefined;
    const value: u8 = 0x42;
    var out: StripOut = undefined;
    for ([_]u32{ std.math.maxInt(u32), 0, 1 }) |picture| {
        rx.reset(picture);
        const len = try wire.encodeOriginal(0, 0, picture, &[_]u8{value}, 1, &pkt);
        try testing.expectEqual(Result.complete, rx.feed(pkt[0..len], &out));
        try testing.expectEqual(picture, out.picture_num);
        try testing.expectEqual(value, out.data[0]);
        pkt[12] = 0x99;
        try testing.expectEqual(Result.wait, rx.feed(pkt[0..len], &out));
        try testing.expectEqual(value, out.data[0]);
    }
}

test "p1 single loss at every position is repaired exactly once" {
    const sizes = [_]u32{ 1, 1389, 1390, 1391, 4000, 5560, 10001 };
    var rx = try Receiver.init(testing.allocator, null, null);
    defer rx.deinit(testing.allocator);
    var strip: [12000]u8 = undefined;

    for (sizes, 0..) |sz, si| {
        const n = wire.fragCount(sz);
        fillPattern(strip[0..sz], @intCast(si + 1));
        var drop: u8 = 0;
        while (drop <= n) : (drop += 1) {
            const picture: u32 = @as(u32, @intCast(si)) * 100 + drop;
            rx.reset(picture);
            var pkt: [max_packet]u8 = undefined;
            var out: StripOut = undefined;
            var completions: u32 = 0;

            var idx: u8 = 0;
            while (idx <= n) : (idx += 1) {
                if (idx == drop) continue;
                const plen = if (idx == n)
                    try wire.encodeParity(2, picture, strip[0..sz], sz, &pkt)
                else
                    try wire.encodeOriginal(2, idx, picture, strip[0..sz], sz, &pkt);
                const r = rx.feed(pkt[0..plen], &out);
                try testing.expect(r != .bad);
                if (r == .complete) {
                    completions += 1;
                    try testing.expectEqual(@as(u8, 2), out.strip_id);
                    try testing.expectEqual(sz, out.data.len);
                    try testing.expectEqualSlices(u8, strip[0..sz], out.data);
                    try testing.expectEqual(drop < n, out.repaired);
                }
            }
            try testing.expectEqual(@as(u32, 1), completions);
        }
    }
}

test "p1 double loss does not complete, duplicates and reorder ignored" {
    var rx = try Receiver.init(testing.allocator, null, null);
    defer rx.deinit(testing.allocator);
    var strip: [4200]u8 = undefined;
    fillPattern(&strip, 0x5A);
    const n = wire.fragCount(strip.len);
    try testing.expectEqual(@as(u8, 4), n);

    var pkts: [5][max_packet]u8 = undefined;
    var lens: [5]usize = undefined;
    for (0..n) |i| {
        lens[i] = try wire.encodeOriginal(0, @intCast(i), 7, &strip, strip.len, &pkts[i]);
    }
    lens[n] = try wire.encodeParity(0, 7, &strip, strip.len, &pkts[n]);

    // Double loss (missing frag 0 and frag 2) must not complete.
    rx.reset(7);
    var out: StripOut = undefined;
    try testing.expectEqual(Result.wait, rx.feed(pkts[1][0..lens[1]], &out));
    try testing.expectEqual(Result.wait, rx.feed(pkts[3][0..lens[3]], &out));
    try testing.expectEqual(Result.wait, rx.feed(pkts[4][0..lens[4]], &out));

    // Out-of-order + duplicate index ignored + late packet after completion.
    rx.reset(7);
    try testing.expectEqual(Result.wait, rx.feed(pkts[4][0..lens[4]], &out));
    try testing.expectEqual(Result.wait, rx.feed(pkts[4][0..lens[4]], &out));
    try testing.expectEqual(Result.wait, rx.feed(pkts[3][0..lens[3]], &out));
    try testing.expectEqual(Result.wait, rx.feed(pkts[0][0..lens[0]], &out));
    try testing.expectEqual(Result.complete, rx.feed(pkts[2][0..lens[2]], &out));
    try testing.expectEqualSlices(u8, &strip, out.data);
    try testing.expect(out.repaired);
    // Late frag 1 after completion must return WAIT, not re-emit.
    try testing.expectEqual(Result.wait, rx.feed(pkts[1][0..lens[1]], &out));
}

const DirectCtx = struct {
    buf: [6000]u8 = @splat(0),
    calls: u32 = 0,
    return_null: bool = false,
    last_need: usize = 0,
};

fn directReserve(user: *anyopaque, strip_id: u8, min_size: usize) ?[]u8 {
    _ = strip_id;
    const ctx: *DirectCtx = @ptrCast(@alignCast(user));
    ctx.calls += 1;
    ctx.last_need = min_size;
    if (ctx.return_null or min_size > ctx.buf.len) return null;
    return ctx.buf[0..min_size];
}

test "p1 direct reassembly uses caller storage exactly once" {
    var dctx = DirectCtx{};
    var rx = try Receiver.init(testing.allocator, directReserve, &dctx);
    defer rx.deinit(testing.allocator);
    var strip: [3000]u8 = undefined;
    fillPattern(&strip, 0x77);
    const n = wire.fragCount(strip.len);
    var pkt: [max_packet]u8 = undefined;
    var out: StripOut = undefined;

    // Null return must report BAD without consuming the fragment.
    dctx.return_null = true;
    rx.reset(1);
    var plen = try wire.encodeParity(1, 1, &strip, strip.len, &pkt);
    try testing.expectEqual(Result.bad, rx.feed(pkt[0..plen], &out));
    try testing.expectEqual(@as(u32, 1), dctx.calls);

    // Parity arrives first, reserve called once, completes into caller buffer.
    dctx.return_null = false;
    dctx.calls = 0;
    try testing.expectEqual(Result.wait, rx.feed(pkt[0..plen], &out));
    try testing.expectEqual(@as(u32, 1), dctx.calls);
    var i: u8 = 1;
    while (i < n) : (i += 1) {
        plen = try wire.encodeOriginal(1, i, 1, &strip, strip.len, &pkt);
        const r = rx.feed(pkt[0..plen], &out);
        if (i + 1 == n) {
            try testing.expectEqual(Result.complete, r);
            try testing.expectEqualSlices(u8, dctx.buf[0..strip.len], out.data);
            try testing.expectEqualSlices(u8, &strip, dctx.buf[0..strip.len]);
        } else {
            try testing.expectEqual(Result.wait, r);
        }
    }
    try testing.expectEqual(@as(u32, 1), dctx.calls);
}

test "p1 malformed packets are rejected" {
    var rx = try Receiver.init(testing.allocator, null, null);
    defer rx.deinit(testing.allocator);
    rx.reset(10);

    var strip: [2000]u8 = undefined;
    fillPattern(&strip, 0x33);
    var pkt: [max_packet]u8 = undefined;
    var out: StripOut = undefined;

    const plen = try wire.encodeOriginal(0, 0, 10, &strip, strip.len, &pkt);

    // Bad magic.
    pkt[0] = 'X';
    try testing.expectEqual(Result.bad, rx.feed(pkt[0..plen], &out));
    pkt[0] = 'P';

    // Truncated.
    try testing.expectEqual(Result.bad, rx.feed(pkt[0 .. plen - 1], &out));

    // Wrong strip_id.
    pkt[2] = 9;
    try testing.expectEqual(Result.bad, rx.feed(pkt[0..plen], &out));
    pkt[2] = 0;

    // Valid frag 0 establishes strip_size=2000; frag 1 claiming 2001 must fail.
    try testing.expectEqual(Result.wait, rx.feed(pkt[0..plen], &out));
    var pkt2: [max_packet]u8 = undefined;
    const plen2 = try wire.encodeOriginal(0, 1, 10, &strip, strip.len, &pkt2);
    @import("../bytes.zig").writeBe32(pkt2[8..12], 2001);
    try testing.expectEqual(Result.bad, rx.feed(pkt2[0..plen2], &out));
}

test "p1 rejects oversized datagrams and out-of-window picture numbers" {
    const bytes = @import("../bytes.zig");
    var rx = try Receiver.init(testing.allocator, null, null);
    defer rx.deinit(testing.allocator);
    rx.reset(5);
    var out: StripOut = undefined;
    const strip = [_]u8{0x42};
    var pkt: [max_packet + 1]u8 = @splat(0);

    // Too short and too long framing is rejected before any state change.
    try testing.expectEqual(Result.bad, rx.feed(pkt[0 .. header_size - 1], &out));
    try testing.expectEqual(Result.bad, rx.feed(&pkt, &out));

    // A packet for another picture is bad.
    const len = try wire.encodeOriginal(0, 0, 6, &strip, 1, pkt[0..max_packet]);
    try testing.expectEqual(Result.bad, rx.feed(pkt[0..len], &out));

    // Declared strip size inconsistent with the payload length.
    _ = try wire.encodeOriginal(0, 0, 5, &strip, 1, pkt[0..max_packet]);
    bytes.writeBe32(pkt[8..12], 2);
    try testing.expectEqual(Result.bad, rx.feed(pkt[0..len], &out));
}

test "p1 incomplete strip is never published on reset" {
    var rx = try Receiver.init(testing.allocator, null, null);
    defer rx.deinit(testing.allocator);
    var strip: [4200]u8 = undefined;
    fillPattern(&strip, 1);
    var pkt: [max_packet]u8 = undefined;
    var out: StripOut = undefined;
    rx.reset(3);
    const len = try wire.encodeOriginal(0, 0, 3, &strip, strip.len, &pkt);
    try testing.expectEqual(Result.wait, rx.feed(pkt[0..len], &out));
    rx.reset(3);
    // The abandoned strip restarts from scratch: same fragment is accepted again.
    try testing.expectEqual(Result.wait, rx.feed(pkt[0..len], &out));
}

test "p1 reserve span smaller than requested is rejected" {
    const Small = struct {
        fn reserve(user: *anyopaque, strip_id: u8, min_size: usize) ?[]u8 {
            _ = strip_id;
            const buf: *[8]u8 = @ptrCast(@alignCast(user));
            return buf[0..@min(min_size, buf.len)];
        }
    };
    var buf: [8]u8 = @splat(0);
    var rx = try Receiver.init(testing.allocator, Small.reserve, &buf);
    defer rx.deinit(testing.allocator);
    rx.reset(0);
    var strip: [2000]u8 = undefined;
    fillPattern(&strip, 2);
    var pkt: [max_packet]u8 = undefined;
    var out: StripOut = undefined;
    const len = try wire.encodeOriginal(0, 0, 0, &strip, strip.len, &pkt);
    try testing.expectEqual(Result.bad, rx.feed(pkt[0..len], &out));
}

test "p1 init failure leaves nothing allocated" {
    // First allocation fails: no receiver is created.
    var failing = std.testing.FailingAllocator.init(testing.allocator, .{ .fail_index = 0 });
    try testing.expectError(error.OutOfMemory, Receiver.init(failing.allocator(), null, null));
    // Storage allocation fails after the receiver exists: it must be released.
    var failing_storage = std.testing.FailingAllocator.init(testing.allocator, .{ .fail_index = 1 });
    try testing.expectError(error.OutOfMemory, Receiver.init(failing_storage.allocator(), null, null));
}

test "p1 deinit releases inline storage" {
    var rx = try Receiver.init(testing.allocator, null, null);
    rx.deinit(testing.allocator);
}
