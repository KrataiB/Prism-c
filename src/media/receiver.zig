//! P2.1 receiver state machine (specification 7.8, 9.5).
//!
//! A ring of four frame slots indexed by frame_id mod 4, each holding one
//! slot per strip. Ingest runs a strictly ordered pipeline:
//!
//! 1. header validation (read-only);
//! 2. read-only replay/expiry shedding (no state mutation);
//! 3. epoch lookup and AEAD verification;
//! 4. frame bookkeeping (highest frame, ring expiry);
//! 5. strip bookkeeping, fragment store and XOR recovery;
//! 6. decode-result gating and dispatch.
//!
//! For inter-coded profiles (AVC/HEVC 4:2:2) a non-IDR strip dispatches only
//! when its exact predecessor decoded successfully; otherwise it is held and
//! reported stale.
//!
//! Ownership: the receiver is single-thread owned and preallocates all
//! reassembly storage in `create`. Configuration is copied; the dispatch
//! user pointer is borrowed. Strip data passed to the callback is valid
//! during the call only. `destroy` accepts null.

const std = @import("std");
const types = @import("../types.zig");
const protocol = @import("../protocol.zig");
const bytes = @import("../bytes.zig");
const keys = @import("keys.zig");
const wire = @import("wire.zig");

const Status = types.Status;

const ring_frames = protocol.p2_ring_frames;

/// Strip bitmap over fragment indices 0..2046.
const Seen = struct {
    bits: [256]u8 = @splat(0),

    fn get(self: *const Seen, idx: u16) bool {
        return (self.bits[idx >> 3] & (@as(u8, 1) << @intCast(idx & 7))) != 0;
    }

    fn set(self: *Seen, idx: u16) void {
        self.bits[idx >> 3] |= @as(u8, 1) << @intCast(idx & 7);
    }
};

const StripSlot = struct {
    active: bool = false,
    complete: bool = false,
    repaired: bool = false,
    has_parity: bool = false,
    is_idr: bool = false,
    last_strip: bool = false,
    frag_count: u16 = 0,
    received: u16 = 0,
    strip_size: u32 = 0,
    seen: Seen = .{},
    data: []u8,
    parity: []u8,
};

const FrameSlot = struct {
    in_use: bool = false,
    expired: bool = false,
    frame_id: u32 = 0,
    pts_90khz: u32 = 0,
    completed_mask: u64 = 0,
    repaired_mask: u64 = 0,
    stale_mask: u64 = 0,
    strips: []StripSlot,
};

const StripTrack = struct {
    has_valid: bool = false,
    valid_frame: u32 = 0,
    has_pending: bool = false,
    pending_frame: u32 = 0,
    has_hwm: bool = false,
    hwm_frame: u32 = 0,
    stale: bool = false,
};

/// A completed strip handed to the application.
pub const StripEvent = struct {
    frame_id: u32,
    pts_90khz: u32,
    strip_id: u8,
    is_idr: bool,
    repaired: bool,
    last_strip: bool,
    data: []const u8, // valid during the callback only
    size: u32,
};

/// Dispatch callback; runs on the receiver thread.
pub const DispatchFn = *const fn (user: ?*anyopaque, ev: *const StripEvent) void;

/// Receiver configuration. `strip_count` is 1..32 (above 16 requires
/// `support_feedback_ext`), `mtu_width` 256..8932 and `max_strip_size` at
/// least one fragment.
pub const Config = struct {
    session_id: u32 = 0,
    profile: u8 = 0,
    strip_count: u8 = 1,
    mtu_width: u16 = protocol.p2_default_mtu_width,
    max_strip_size: u32 = 1,
    require_auth: bool = false,
    support_feedback_ext: bool = false,
    on_strip: ?DispatchFn = null,
    user: ?*anyopaque = null,
};

/// Receiver state (C `prism_p2_rx`).
pub const Receiver = struct {
    allocator: std.mem.Allocator,
    cfg: Config,
    has_highest: bool = false,
    highest_frame: u32 = 0,
    has_watermark: bool = false,
    expired_watermark: u32 = 0,
    slots: [ring_frames]FrameSlot,
    track: []StripTrack,
    scratch: []u8,
    total_completed: u64 = 0,
    total_repaired: u64 = 0,
    total_expired_incomplete: u64 = 0,
    loss_ewma_permille: u32 = 0,
    rx_jitter_us: u32 = 0,
};

fn isInterCoded(profile: u8) bool {
    return profile == @backingInt(protocol.CodecProfile.avc_422) or
        profile == @backingInt(protocol.CodecProfile.hevc_422);
}

fn resetFrameSlot(slot: *FrameSlot, strip_count: u8) void {
    slot.in_use = false;
    slot.expired = false;
    slot.frame_id = 0;
    slot.pts_90khz = 0;
    slot.completed_mask = 0;
    slot.repaired_mask = 0;
    slot.stale_mask = 0;
    for (slot.strips[0..strip_count]) |*ss| {
        ss.active = false;
        ss.complete = false;
        ss.repaired = false;
        ss.has_parity = false;
        ss.is_idr = false;
        ss.last_strip = false;
        ss.frag_count = 0;
        ss.received = 0;
        ss.strip_size = 0;
        ss.seen = .{};
    }
}

/// Preallocate all reassembly storage. On error `out` is left null.
pub fn create(allocator: std.mem.Allocator, cfg: *const Config, out: *?*Receiver) Status!void {
    out.* = null;
    if (cfg.profile > @backingInt(protocol.CodecProfile.l2) or
        cfg.strip_count == 0 or cfg.strip_count > protocol.p2_max_strips or
        cfg.mtu_width < protocol.p2_min_mtu_width or cfg.mtu_width > protocol.p2_max_mtu_width or
        cfg.max_strip_size == 0 or
        wire.fragCount(cfg.max_strip_size, cfg.mtu_width) == 0)
    {
        return error.Invalid;
    }
    if (cfg.strip_count > 16 and !cfg.support_feedback_ext) return error.Invalid;

    const rx = try allocator.create(Receiver);
    errdefer allocator.destroy(rx);

    var slots: [ring_frames]FrameSlot = undefined;
    for (&slots) |*fs| fs.* = .{ .strips = &.{} };
    var allocated: usize = 0;
    errdefer {
        for (slots[0..allocated]) |slot| {
            for (slot.strips) |ss| {
                allocator.free(ss.data);
                allocator.free(ss.parity);
            }
            allocator.free(slot.strips);
        }
    }

    const track = try allocator.alloc(StripTrack, cfg.strip_count);
    errdefer allocator.free(track);
    const scratch = try allocator.alloc(u8, cfg.mtu_width);
    errdefer allocator.free(scratch);

    const ring: usize = ring_frames;
    while (allocated < ring) : (allocated += 1) {
        const strips = try allocator.alloc(StripSlot, cfg.strip_count);
        for (strips) |*ss| ss.* = .{ .data = &.{}, .parity = &.{} };
        var ready: usize = 0;
        errdefer {
            for (strips[0..ready]) |ss| {
                allocator.free(ss.data);
                allocator.free(ss.parity);
            }
            allocator.free(strips);
        }
        for (strips) |*ss| {
            ss.data = try allocator.alloc(u8, cfg.max_strip_size);
            errdefer allocator.free(ss.data);
            ss.parity = try allocator.alloc(u8, cfg.mtu_width);
            ready += 1;
        }
        slots[allocated].strips = strips;
    }

    rx.* = .{
        .allocator = allocator,
        .cfg = cfg.*,
        .slots = slots,
        .track = track,
        .scratch = scratch,
    };
    out.* = rx;
}

/// Free the receiver and all ring storage. Accepts null.
pub fn destroy(self: ?*Receiver) void {
    const rx = self orelse return;
    const alloc = rx.allocator;
    const strip_count: usize = rx.cfg.strip_count;
    for (&rx.slots) |*slot| {
        if (slot.strips.len != 0) {
            for (slot.strips[0..strip_count]) |ss| {
                alloc.free(ss.data);
                alloc.free(ss.parity);
            }
            alloc.free(slot.strips);
        }
    }
    alloc.free(rx.track);
    alloc.free(rx.scratch);
    alloc.destroy(rx);
}

/// Expire incomplete strips of one frame slot (7.8 Expiry). A strip's
/// validity is cleared and its stale bit set only when it has no newer
/// valid reference. The slot keeps its metadata for feedback until reuse.
fn expireSlotStrips(rx: *Receiver, slot: *FrameSlot) void {
    if (!slot.in_use or slot.expired) return;
    slot.expired = true;
    for (0..rx.cfg.strip_count) |b| {
        if (((slot.completed_mask >> @intCast(b)) & 1) == 0) {
            rx.total_expired_incomplete += 1;
            const tr = &rx.track[b];
            if (!tr.has_valid or types.frameDiff(tr.valid_frame, slot.frame_id) <= 0) {
                tr.has_valid = false;
                tr.stale = true;
                slot.stale_mask |= @as(u64, 1) << @intCast(b);
            }
        }
    }
}

/// Advance the monotonic expiry watermark and invalidate everything older
/// (7.8 Expiry). A lower watermark than the last one is ignored.
pub fn expire(rx: *Receiver, min_wanted_frame: u32) void {
    if (rx.has_watermark and types.frameDiff(min_wanted_frame, rx.expired_watermark) <= 0) return;
    rx.has_watermark = true;
    rx.expired_watermark = min_wanted_frame;

    for (rx.track) |*tr| {
        if (tr.has_pending and types.frameDiff(tr.pending_frame, min_wanted_frame) < 0) {
            tr.has_pending = false;
            tr.stale = true;
        }
        if (tr.has_hwm and types.frameDiff(tr.hwm_frame, min_wanted_frame) < 0) {
            tr.has_hwm = false;
        }
        // Invalidate a valid frame older than watermark - 1 (covers an
        // entirely absent predecessor).
        if (tr.has_valid and types.frameDiff(tr.valid_frame, min_wanted_frame -% 1) < 0) {
            tr.has_valid = false;
            tr.stale = true;
        }
    }

    for (&rx.slots) |*slot| {
        if (slot.in_use and types.frameDiff(slot.frame_id, min_wanted_frame) < 0) {
            expireSlotStrips(rx, slot);
        }
    }
}

/// Report the synchronous decode result for a dispatched inter-coded strip.
/// Accepted only for the matching pending (frame_id, strip_id) not below the
/// watermark; otherwise returns P2_Old. Success commits the valid frame and
/// clears stale; failure leaves the strip invalid and sets stale.
pub fn reportDecode(rx: *Receiver, frame_id: u32, strip_id: u8, ok: bool) Status!void {
    if (strip_id >= rx.cfg.strip_count) return error.Invalid;
    if (rx.has_watermark and types.frameDiff(frame_id, rx.expired_watermark) < 0) return error.P2_Old;
    const tr = &rx.track[strip_id];
    if (!tr.has_pending or tr.pending_frame != frame_id) return error.P2_Old;
    tr.has_pending = false;
    if (ok) {
        tr.has_valid = true;
        tr.valid_frame = frame_id;
        tr.stale = false;
    } else {
        tr.has_valid = false;
        tr.stale = true;
    }
}

/// Ingest one DATA or PARITY datagram. Outcomes with wire semantic 0 are
/// distinct errors: P2_Old, P2_Dup and P2_Stale.
pub fn ingest(rx: *Receiver, pkt: []const u8, ks: ?*const keys.MediaContext, now_ns: u64) Status!void {
    if (ks) |k| _ = try keys.getInfo(k);

    // 1. Header validation (read-only).
    const hdr = try wire.headerDecode(pkt);
    if (hdr.msg_type != @backingInt(protocol.MsgType.data) and
        hdr.msg_type != @backingInt(protocol.MsgType.parity)) return error.Invalid;
    if (hdr.session_id != rx.cfg.session_id) return error.P2_Session;
    if (hdr.codec_profile != rx.cfg.profile) return error.Invalid;
    if (hdr.strip_id >= rx.cfg.strip_count or hdr.mtu_width != rx.cfg.mtu_width) return error.Invalid;
    if (hdr.strip_size == 0 or hdr.strip_size > rx.cfg.max_strip_size) return error.Invalid;

    const n = wire.fragCount(hdr.strip_size, hdr.mtu_width);
    if (n == 0) return error.Invalid;
    const is_parity = hdr.msg_type == @backingInt(protocol.MsgType.parity);
    if (if (is_parity) hdr.frag_idx != n else hdr.frag_idx >= n) return error.Invalid;

    const auth = (hdr.flags & protocol.Flags.auth) != 0;
    if (rx.cfg.require_auth and !auth) return error.P2_Auth;
    const expected_pay: usize = if (is_parity)
        @min(@as(usize, hdr.mtu_width), @as(usize, hdr.strip_size))
    else blk: {
        const offset: u32 = @as(u32, hdr.frag_idx) * @as(u32, hdr.mtu_width);
        const rem: u32 = hdr.strip_size - offset;
        break :blk @min(@as(usize, hdr.mtu_width), @as(usize, rem));
    };
    const expected_total = wire.header_size + expected_pay + (if (auth) wire.tag_size else 0);
    if (pkt.len != expected_total) return error.Invalid;

    // 2. Read-only pre-AEAD replay/expiry shedding (7.8).
    if (rx.has_watermark and types.frameDiff(hdr.frame_id, rx.expired_watermark) < 0) return error.P2_Old;
    if (rx.has_highest and types.frameDiff(hdr.frame_id, rx.highest_frame) <= -4) return error.P2_Old;

    // 3. Epoch and AEAD verification before any state mutation.
    var verified_hdr: wire.Header = .{};
    var pay_len: usize = 0;
    try wire.openPacket(pkt, ks, 0, now_ns, rx.cfg.require_auth, &verified_hdr, rx.scratch, &pay_len);

    // 4. Frame bookkeeping (only after AEAD succeeds).
    if (!rx.has_highest) {
        rx.has_highest = true;
        rx.highest_frame = hdr.frame_id;
    } else if (types.frameDiff(hdr.frame_id, rx.highest_frame) > 0) {
        const min_keep = hdr.frame_id -% 3;
        for (&rx.slots) |*s| {
            if (s.in_use and types.frameDiff(s.frame_id, min_keep) < 0) expireSlotStrips(rx, s);
        }
        rx.highest_frame = hdr.frame_id;
    }

    const slot = &rx.slots[hdr.frame_id & 3];
    if (!slot.in_use or slot.frame_id != hdr.frame_id) {
        if (slot.in_use and types.frameDiff(slot.frame_id, hdr.frame_id) > 0) return error.P2_Old;
        resetFrameSlot(slot, rx.cfg.strip_count);
        slot.in_use = true;
        slot.frame_id = hdr.frame_id;
        slot.pts_90khz = hdr.pts_90khz;
    } else if (slot.expired) {
        return error.P2_Old;
    }

    // 5. Strip consistency, duplicate check, store and XOR recovery.
    const ss = &slot.strips[hdr.strip_id];
    if (ss.complete) return error.P2_Dup;
    if (ss.active) {
        if (ss.strip_size != hdr.strip_size) return error.Invalid;
        if (ss.seen.get(hdr.frag_idx)) return error.P2_Dup;
    } else {
        ss.active = true;
        ss.frag_count = n;
        ss.strip_size = hdr.strip_size;
        ss.is_idr = (hdr.flags & protocol.Flags.idr) != 0;
        ss.last_strip = (hdr.flags & protocol.Flags.last_strip) != 0;
    }

    if (is_parity) {
        @memcpy(ss.parity[0..pay_len], rx.scratch[0..pay_len]);
        ss.has_parity = true;
    } else {
        const offset: u32 = @as(u32, hdr.frag_idx) * @as(u32, hdr.mtu_width);
        @memcpy(ss.data[offset..][0..pay_len], rx.scratch[0..pay_len]);
    }
    ss.seen.set(hdr.frag_idx);
    ss.received += 1;

    if (ss.received < ss.frag_count) return;
    var repaired = false;
    if (ss.has_parity) {
        var missing: u16 = 0;
        var found = false;
        for (0..ss.frag_count) |i| {
            const idx: u16 = @intCast(i);
            if (!ss.seen.get(idx)) {
                missing = idx;
                found = true;
                break;
            }
        }
        if (found) {
            const parity_len: usize = @min(@as(usize, hdr.mtu_width), @as(usize, ss.strip_size));
            const miss_off: u32 = @as(u32, missing) * @as(u32, hdr.mtu_width);
            const miss_rem: u32 = ss.strip_size - miss_off;
            const miss_len: usize = @min(@as(usize, hdr.mtu_width), @as(usize, miss_rem));
            const dst = ss.data[miss_off..][0..miss_len];
            @memcpy(dst, ss.parity[0..miss_len]);
            for (0..ss.frag_count) |i| {
                if (i == missing) continue;
                const off: u32 = @as(u32, @intCast(i)) * @as(u32, hdr.mtu_width);
                const rem: u32 = ss.strip_size - off;
                var chunk: usize = @min(parity_len, @as(usize, rem));
                chunk = @min(chunk, miss_len);
                const src = ss.data[off..][0..chunk];
                for (dst[0..chunk], src) |*d, s| d.* ^= s;
            }
            repaired = true;
        }
    }

    ss.complete = true;
    ss.repaired = repaired;
    slot.completed_mask |= @as(u64, 1) << @intCast(hdr.strip_id);
    rx.total_completed += 1;
    if (repaired) {
        slot.repaired_mask |= @as(u64, 1) << @intCast(hdr.strip_id);
        rx.total_repaired += 1;
    }

    // Integer EWMA loss estimate, alpha = 1/8.
    const sample_loss: u32 = if (repaired) 1000 / @as(u32, ss.frag_count) else 0;
    rx.loss_ewma_permille = (rx.loss_ewma_permille * 7 + sample_loss) / 8;

    // 6. Dispatch gating (7.8 Dispatch).
    const tr = &rx.track[hdr.strip_id];
    if (isInterCoded(rx.cfg.profile)) {
        if (tr.has_hwm and types.frameDiff(hdr.frame_id, tr.hwm_frame) <= 0) return error.P2_Old;
        if (!ss.is_idr) {
            const pred_frame = hdr.frame_id -% 1;
            const pred_ok = tr.has_valid and tr.valid_frame == pred_frame and !tr.has_pending;
            if (!pred_ok) {
                tr.stale = true;
                slot.stale_mask |= @as(u64, 1) << @intCast(hdr.strip_id);
                return error.P2_Stale;
            }
        }
        tr.has_hwm = true;
        tr.hwm_frame = hdr.frame_id;
        tr.has_pending = true;
        tr.pending_frame = hdr.frame_id;
    } else {
        tr.has_hwm = true;
        tr.hwm_frame = hdr.frame_id;
        tr.has_valid = true;
        tr.valid_frame = hdr.frame_id;
        tr.stale = false;
    }

    if (rx.cfg.on_strip) |cb| {
        const ev: StripEvent = .{
            .frame_id = hdr.frame_id,
            .pts_90khz = slot.pts_90khz,
            .strip_id = hdr.strip_id,
            .is_idr = ss.is_idr,
            .repaired = ss.repaired,
            .last_strip = ss.last_strip,
            .data = ss.data[0..ss.strip_size],
            .size = ss.strip_size,
        };
        cb(rx.cfg.user, &ev);
    }
}

/// Build the feedback message for `frame_id` from the ring slot and the
/// per-strip stale flags (7.3).
pub fn getFeedback(rx: *const Receiver, frame_id: u32, out_fb: *wire.Feedback) void {
    out_fb.* = .{};
    out_fb.ack_frame = frame_id;
    const slot = &rx.slots[frame_id & 3];
    if (slot.in_use and slot.frame_id == frame_id) {
        out_fb.completed_mask = slot.completed_mask;
        out_fb.repaired_mask = slot.repaired_mask;
        out_fb.stale_idr_mask = slot.stale_mask;
    }
    for (rx.track, 0..) |tr, b| {
        if (tr.stale) out_fb.stale_idr_mask |= @as(u64, 1) << @intCast(b);
    }
    out_fb.loss_permille = @intCast(@min(rx.loss_ewma_permille, 1000));
    out_fb.rx_jitter_us = @intCast(@min(rx.rx_jitter_us, 65535));
    out_fb.fec_hint = @backingInt(protocol.FecHint.xor);
    const any = out_fb.completed_mask | out_fb.repaired_mask | out_fb.stale_idr_mask;
    out_fb.extended = any > 0xFFFF;
}

// ---------------------------------------------------------------------------
// Tests

const testing = std.testing;

fn initTestKeys(ks: *keys.MediaContext, sid: u32) void {
    var master: [32]u8 = undefined;
    var salt: [32]u8 = undefined;
    for (0..32) |i| {
        master[i] = @intCast(i + 1);
        salt[i] = @intCast(0xA0 + i);
    }
    keys.init(ks, &master, &salt, sid, .aes_128_gcm, 0, std.time.ns_per_s) catch unreachable;
}

const Capture = struct {
    count: usize = 0,
    last_frame: u32 = 0,
    last_strip: u8 = 0,

    fn onStrip(user: ?*anyopaque, ev: *const StripEvent) void {
        const self: *Capture = @ptrCast(@alignCast(user.?));
        self.count += 1;
        self.last_frame = ev.frame_id;
        self.last_strip = ev.strip_id;
    }
};

const Harness = struct {
    ks: keys.MediaContext,
    cap: Capture = .{},
    rx: ?*Receiver = null,

    fn init(allocator: std.mem.Allocator, profile: u8, strip_count: u8, max_strip_size: u32) !*Harness {
        const h = try allocator.create(Harness);
        errdefer allocator.destroy(h);
        // cap.user must point at the heap-stable Capture, not the stack copy.
        initTestKeys(&h.ks, 0x0001_0203);
        const cfg: Config = .{
            .session_id = 0x0001_0203,
            .profile = profile,
            .strip_count = strip_count,
            .mtu_width = 1390,
            .max_strip_size = max_strip_size,
            .require_auth = true,
            .support_feedback_ext = true,
            .on_strip = Capture.onStrip,
            .user = &h.cap,
        };
        h.cap = .{};
        try create(allocator, &cfg, &h.rx);
        return h;
    }

    fn deinit(self: *Harness) void {
        const allocator = self.rx.?.allocator;
        destroy(self.rx);
        keys.zeroizeAll(&self.ks);
        allocator.destroy(self);
    }
};

const Datagram = struct {
    buf: [256]u8 = @splat(0),
    len: usize = 0,

    fn slice(self: *const Datagram) []const u8 {
        return self.buf[0..self.len];
    }
};

fn sealData(h: *Harness, frame_id: u32, strip_id: u8, flags: u8, data: []const u8) Datagram {
    const hdr: wire.Header = .{
        .msg_type = @backingInt(protocol.MsgType.data),
        .flags = flags,
        .codec_profile = h.rx.?.cfg.profile,
        .session_id = 0x0001_0203,
        .frame_id = frame_id,
        .strip_id = strip_id,
        .frag_idx = 0,
        .mtu_width = 1390,
        .strip_size = @intCast(data.len),
    };
    var dg: Datagram = .{};
    wire.sealPacket(&hdr, &h.ks, 0, data, &dg.buf, &dg.len) catch unreachable;
    return dg;
}

test "factory validation" {
    var rx: ?*Receiver = null;
    try testing.expectError(error.Invalid, create(testing.allocator, &.{ .strip_count = 1, .mtu_width = 255, .max_strip_size = 512 }, &rx));
    try testing.expectEqual(@as(?*Receiver, null), rx);
}

test "factory accepts minimums and rejects out-of-range configs" {
    var cfg: Config = .{ .session_id = 7, .profile = 0, .strip_count = 1, .mtu_width = 256, .max_strip_size = 512 };
    var rx: ?*Receiver = null;
    try create(testing.allocator, &cfg, &rx);
    destroy(rx);

    cfg.strip_count = 0;
    try testing.expectError(error.Invalid, create(testing.allocator, &cfg, &rx));
    cfg.strip_count = 17; // more than 16 strips needs FEEDBACK_EXT support
    try testing.expectError(error.Invalid, create(testing.allocator, &cfg, &rx));
    cfg.support_feedback_ext = true;
    cfg.max_strip_size = std.math.maxInt(u32);
    try testing.expectError(error.Invalid, create(testing.allocator, &cfg, &rx));
    cfg.strip_count = 1;
    cfg.max_strip_size = 512;
    cfg.profile = 0xFF;
    try testing.expectError(error.Invalid, create(testing.allocator, &cfg, &rx));
    destroy(null);
}

test "IDR dispatches immediately; forged packet does not advance state" {
    const h = try Harness.init(testing.allocator, @backingInt(protocol.CodecProfile.avc_422), 9, 4096);
    defer h.deinit();
    const data: [100]u8 = @splat(0x42);
    const z = std.time.ns_per_s;

    // Frame 10, strip 0, IDR -> dispatch.
    var pkt = sealData(h, 10, 0, protocol.Flags.auth | protocol.Flags.encrypted | protocol.Flags.idr, &data);
    try ingest(h.rx.?, pkt.slice(), &h.ks, z);
    try testing.expectEqual(@as(usize, 1), h.cap.count);
    try testing.expectEqual(@as(u32, 10), h.cap.last_frame);

    // Forged frame 1000 with a bad tag must not advance highest_frame or
    // expire frame 10. The tag is the last 16 bytes of the datagram.
    pkt = sealData(h, 1000, 0, protocol.Flags.auth | protocol.Flags.encrypted | protocol.Flags.idr, &data);
    pkt.buf[pkt.len - 1] ^= 0xFF;
    try testing.expectError(error.P2_Auth, ingest(h.rx.?, pkt.slice(), &h.ks, z));
    try testing.expectEqual(@as(u32, 10), h.cap.last_frame);
    try testing.expectEqual(@as(u32, 10), h.rx.?.highest_frame);
}

test "inter-coded predecessor gating, stale report and feedback" {
    const h = try Harness.init(testing.allocator, @backingInt(protocol.CodecProfile.avc_422), 1, 4096);
    defer h.deinit();
    const data: [100]u8 = @splat(0x42);
    const z = std.time.ns_per_s;

    var pkt = sealData(h, 10, 0, protocol.Flags.auth | protocol.Flags.idr, &data);
    try ingest(h.rx.?, pkt.slice(), &h.ks, z);
    try testing.expectEqual(@as(usize, 1), h.cap.count);

    // Decode success for frame 10 -> frame 11 non-IDR dispatches.
    try reportDecode(h.rx.?, 10, 0, true);
    pkt = sealData(h, 11, 0, protocol.Flags.auth, &data);
    try ingest(h.rx.?, pkt.slice(), &h.ks, z);
    try testing.expectEqual(@as(usize, 2), h.cap.count);

    // Frame 12 while frame 11 decode is pending -> stale, no dispatch.
    pkt = sealData(h, 12, 0, protocol.Flags.auth, &data);
    try testing.expectError(error.P2_Stale, ingest(h.rx.?, pkt.slice(), &h.ks, z));
    try testing.expectEqual(@as(usize, 2), h.cap.count);

    var fb: wire.Feedback = .{};
    getFeedback(h.rx.?, 12, &fb);
    try testing.expect((fb.stale_idr_mask & 1) != 0);
}

test "expiry watermark is monotonic and sheds old frames" {
    const h = try Harness.init(testing.allocator, @backingInt(protocol.CodecProfile.raw), 1, 4096);
    defer h.deinit();
    const data: [100]u8 = @splat(0x11);
    const z = std.time.ns_per_s;

    var pkt = sealData(h, 20, 0, protocol.Flags.auth, &data);
    try ingest(h.rx.?, pkt.slice(), &h.ks, z);
    expire(h.rx.?, 25);
    expire(h.rx.?, 22); // lower value ignored
    try testing.expectEqual(@as(u32, 25), h.rx.?.expired_watermark);

    // Frame 24 is rejected before AEAD as old.
    pkt = sealData(h, 24, 0, protocol.Flags.auth, &data);
    try testing.expectError(error.P2_Old, ingest(h.rx.?, pkt.slice(), &h.ks, z));
    // A frame at the watermark is accepted.
    pkt = sealData(h, 25, 0, protocol.Flags.auth, &data);
    try ingest(h.rx.?, pkt.slice(), &h.ks, z);
}

test "read-only shedding at highest - 4" {
    const h = try Harness.init(testing.allocator, @backingInt(protocol.CodecProfile.raw), 1, 4096);
    defer h.deinit();
    const data: [10]u8 = @splat(0);
    const z = std.time.ns_per_s;
    var pkt = sealData(h, 100, 0, protocol.Flags.auth, &data);
    try ingest(h.rx.?, pkt.slice(), &h.ks, z);
    pkt = sealData(h, 96, 0, protocol.Flags.auth, &data);
    try testing.expectError(error.P2_Old, ingest(h.rx.?, pkt.slice(), &h.ks, z));
    pkt = sealData(h, 97, 0, protocol.Flags.auth, &data);
    try ingest(h.rx.?, pkt.slice(), &h.ks, z);
}

test "duplicates and completed strips are discarded" {
    const h = try Harness.init(testing.allocator, @backingInt(protocol.CodecProfile.raw), 1, 4096);
    defer h.deinit();
    const data: [100]u8 = @splat(0);
    const z = std.time.ns_per_s;
    const pkt = sealData(h, 1, 0, protocol.Flags.auth, &data);
    try ingest(h.rx.?, pkt.slice(), &h.ks, z);
    try testing.expectError(error.P2_Dup, ingest(h.rx.?, pkt.slice(), &h.ks, z));
    try testing.expectEqual(@as(usize, 1), h.cap.count);
}

test "XOR parity recovers one missing fragment and marks it repaired" {
    var ks: keys.MediaContext = undefined;
    initTestKeys(&ks, 5);
    defer keys.zeroizeAll(&ks);
    var cap: Capture = .{};
    const cfg: Config = .{
        .session_id = 5,
        .profile = @backingInt(protocol.CodecProfile.raw),
        .strip_count = 1,
        .mtu_width = 256,
        .max_strip_size = 1024,
        .on_strip = Capture.onStrip,
        .user = &cap,
    };
    var rx: ?*Receiver = null;
    try create(testing.allocator, &cfg, &rx);
    defer destroy(rx);

    var data: [600]u8 = undefined;
    for (0..data.len) |i| data[i] = @intCast(i & 0xFF);
    const n = wire.fragCount(data.len, 256);

    // Build originals and XOR parity (fragment lengths 256, 256, 88).
    var parity: [256]u8 = @splat(0);
    var frags: [3][256]u8 = undefined;
    var frag_lens: [3]usize = undefined;
    for (0..n) |i| {
        const off = i * 256;
        const len = @min(@as(usize, 256), data.len - off);
        frag_lens[i] = len;
        @memcpy(frags[i][0..len], data[off..][0..len]);
        @memset(frags[i][len..], 0);
        for (0..len) |j| parity[j] ^= frags[i][j];
    }
    const parity_len: usize = @min(@as(usize, 256), data.len);

    // Send fragments 0 and 2, then parity: fragment 1 is recovered.
    for ([_]u16{ 0, 2 }) |i| {
        const hdr: wire.Header = .{
            .msg_type = @backingInt(protocol.MsgType.data),
            .flags = protocol.Flags.auth,
            .codec_profile = @backingInt(protocol.CodecProfile.raw),
            .session_id = 5,
            .frame_id = 3,
            .strip_id = 0,
            .frag_idx = i,
            .mtu_width = 256,
            .strip_size = data.len,
        };
        var pkt: [512]u8 = undefined;
        var len: usize = 0;
        try wire.sealPacket(&hdr, &ks, 0, frags[i][0..frag_lens[i]], &pkt, &len);
        try ingest(rx.?, pkt[0..len], &ks, 0);
        try testing.expectEqual(@as(usize, 0), cap.count);
    }
    const phdr: wire.Header = .{
        .msg_type = @backingInt(protocol.MsgType.parity),
        .flags = protocol.Flags.auth,
        .codec_profile = @backingInt(protocol.CodecProfile.raw),
        .session_id = 5,
        .frame_id = 3,
        .strip_id = 0,
        .frag_idx = n,
        .mtu_width = 256,
        .strip_size = data.len,
    };
    var pkt: [512]u8 = undefined;
    var len: usize = 0;
    try wire.sealPacket(&phdr, &ks, 0, parity[0..parity_len], &pkt, &len);
    try ingest(rx.?, pkt[0..len], &ks, 0);
    try testing.expectEqual(@as(usize, 1), cap.count);
    try testing.expectEqual(@as(u64, 1), rx.?.total_repaired);

    var fb: wire.Feedback = .{};
    getFeedback(rx.?, 3, &fb);
    try testing.expect((fb.repaired_mask & 1) != 0);
    try testing.expect((fb.completed_mask & 1) != 0);
    try testing.expectEqual(@as(u8, @backingInt(protocol.FecHint.xor)), fb.fec_hint);
}

test "malformed datagrams are rejected without dispatch" {
    const h = try Harness.init(testing.allocator, @backingInt(protocol.CodecProfile.raw), 1, 4096);
    defer h.deinit();
    const data: [100]u8 = @splat(0);
    const z = std.time.ns_per_s;

    // Wrong session id.
    var pkt = sealData(h, 1, 0, protocol.Flags.auth, &data);
    bytes.writeBe32(pkt.buf[4..8], 0xDEAD);
    try testing.expectError(error.P2_Session, ingest(h.rx.?, pkt.slice(), &h.ks, z));
    // Wrong codec profile.
    pkt = sealData(h, 1, 0, protocol.Flags.auth, &data);
    pkt.buf[3] = 0x70;
    try testing.expectError(error.Invalid, ingest(h.rx.?, pkt.slice(), &h.ks, z));
    // Strip id beyond the configured count.
    pkt = sealData(h, 1, 1, protocol.Flags.auth, &data);
    try testing.expectError(error.Invalid, ingest(h.rx.?, pkt.slice(), &h.ks, z));
    // Wrong mtu width.
    pkt = sealData(h, 1, 0, protocol.Flags.auth, &data);
    bytes.writeBe16(pkt.buf[18..20], 1400);
    try testing.expectError(error.Invalid, ingest(h.rx.?, pkt.slice(), &h.ks, z));
    // strip_size above the configured maximum.
    pkt = sealData(h, 1, 0, protocol.Flags.auth, &data);
    bytes.writeBe32(pkt.buf[20..24], 5000);
    try testing.expectError(error.Invalid, ingest(h.rx.?, pkt.slice(), &h.ks, z));
    // Truncated.
    try testing.expectError(error.Invalid, ingest(h.rx.?, pkt.buf[0..10], &h.ks, z));
    // require_auth rejects unauthenticated data.
    pkt = sealData(h, 1, 0, 0, &data);
    try testing.expectError(error.P2_Auth, ingest(h.rx.?, pkt.slice(), &h.ks, z));
    // One extra trailing byte breaks the exact datagram length.
    pkt = sealData(h, 1, 0, protocol.Flags.auth, &data);
    try testing.expectError(error.Invalid, ingest(h.rx.?, pkt.buf[0 .. pkt.len + 1], &h.ks, z));
    try testing.expectEqual(@as(usize, 0), h.cap.count);
}

test "a closed key schedule is a state error; report below the watermark is old" {
    const h = try Harness.init(testing.allocator, @backingInt(protocol.CodecProfile.avc_422), 1, 4096);
    defer h.deinit();
    const data: [100]u8 = @splat(0);
    const pkt = sealData(h, 1, 0, protocol.Flags.auth | protocol.Flags.idr, &data);
    try ingest(h.rx.?, pkt.slice(), &h.ks, 0);

    // report_decode rejects an out-of-range strip id and a non-pending frame.
    try testing.expectError(error.Invalid, reportDecode(h.rx.?, 1, 1, true));
    try testing.expectError(error.P2_Old, reportDecode(h.rx.?, 99, 0, true));
    // A failed decode leaves the strip invalid and stale.
    try reportDecode(h.rx.?, 1, 0, false);
    try testing.expect(h.rx.?.track[0].stale);
    // Expiry clears the pending decode; a late report is then old. A fresh
    // IDR dispatches again and can be reported below the new watermark.
    const idr2 = sealData(h, 2, 0, protocol.Flags.auth | protocol.Flags.idr, &data);
    try ingest(h.rx.?, idr2.slice(), &h.ks, 0);
    expire(h.rx.?, 3);
    try testing.expectError(error.P2_Old, reportDecode(h.rx.?, 2, 0, true));

    // Zeroized schedule: ingest reports State.
    keys.zeroizeAll(&h.ks);
    try testing.expectError(error.State, ingest(h.rx.?, pkt.slice(), &h.ks, 0));
}
