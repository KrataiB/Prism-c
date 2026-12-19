//! Native lossless strip codecs L1/L2/L3/T3/T4 (specification 6.6), ported
//! from src/codec/encode.c, src/codec/decode.c and src/codec/codec_internal.h.
//!
//! A strip is planar 8-bit 4:2:2: every plane (Y, U, V) is addressed by its own
//! stride and the caller keeps ownership of every buffer. Encoders borrow
//! their input and output for the duration of the call; decoders write only
//! into the caller's output planes. Allocations made inside T4 come from an
//! internal allocator and never escape (the testing allocator in test builds,
//! the page allocator otherwise).
//!
//! Thread expectations: no global mutable state outside the test-only
//! allocator hook, so concurrent calls on disjoint buffers are safe; a single
//! strip's buffers must not be shared between an in-flight encode and decode.
//!
//! Oracle note: the C API reports a status through a negative `int` and the
//! encoded length through both the return value and `out_len`. The Zig port
//! returns the length as `Status!usize`; `types.statusValue` maps the error
//! set to the same numeric registry.

const std = @import("std");
const builtin = @import("builtin");
const geometry = @import("geometry.zig");
const types = @import("../types.zig");

pub const Status = types.Status;
pub const LosslessCodec = geometry.LosslessCodec;

/// Borrowed input planes of one strip. `width` must be a multiple of 128 and
/// each stride at least its plane width; all addressed rows must lie inside
/// the plane slice.
pub const Strip = struct {
    width: u16,
    height: u16,
    y: []const u8,
    u: []const u8,
    v: []const u8,
    y_stride: usize,
    u_stride: usize,
    v_stride: usize,
};

/// Caller-owned output planes of one strip, same layout rules as `Strip`.
pub const StripMut = struct {
    width: u16,
    height: u16,
    y: []u8,
    u: []u8,
    v: []u8,
    y_stride: usize,
    u_stride: usize,
    v_stride: usize,
};

/// Scratch allocator for T4 state: the testing allocator in test builds so
/// leaks surface, the page allocator otherwise (no libc dependency).
const allocator = if (builtin.is_test) std.testing.allocator else std.heap.page_allocator;

var test_allocator_override: ?std.mem.Allocator = null;

/// Testing hook: routes the T4 scratch allocations through
/// `allocator_override` until the next call. Only available in test builds.
pub fn setAllocatorForTesting(allocator_override: std.mem.Allocator) void {
    if (!builtin.is_test) @compileError("setAllocatorForTesting is test-only");
    test_allocator_override = allocator_override;
}

fn scratchAllocator() std.mem.Allocator {
    return test_allocator_override orelse allocator;
}

/// Maximum run length of a T4 vertical decimal run (6.6).
pub const max_run_t4: u8 = 30;

const pow10 = [8]u32{ 1, 10, 100, 1_000, 10_000, 100_000, 1_000_000, 10_000_000 };
const block_samples: usize = 64;
const group_samples: usize = 16;
const max_block_bytes: usize = 1 + block_samples;
const max_split_bytes: usize = 1 + 4 * (1 + group_samples);
const split_tag_l2: u8 = 16;
const split_tag_l3: u8 = 6;
const run_tag_t4: u8 = 3;

/// Two-byte strip magic, or {0, 0} for an unknown codec.
fn codecMagic(codec: LosslessCodec) [2]u8 {
    return switch (codec) {
        .l1 => .{ 'L', '1' },
        .l2 => .{ 'L', '2' },
        .l3 => .{ 'L', '3' },
        .t3 => .{ 'T', '3' },
        .t4 => .{ 'T', '4' },
        _ => .{ 0, 0 },
    };
}

/// True when `height` rows of `plane_width` bytes at `stride` fit in `plane`.
fn planeFits(plane: []const u8, stride: usize, plane_width: usize, height: u16) bool {
    std.debug.assert(height > 0);
    if (stride < plane_width) return false;
    const last_row_start = std.math.mul(usize, height - 1, stride) catch return false;
    const end = std.math.add(usize, last_row_start, plane_width) catch return false;
    return end <= plane.len;
}

/// Layout validation shared by encode and decode: 128-aligned width, nonzero
/// height, stride and allocation bounds for all three planes, and a stream
/// budget that fits the C `int` return.
fn validLayout(
    width: u16,
    height: u16,
    y: []const u8,
    u: []const u8,
    v: []const u8,
    y_stride: usize,
    u_stride: usize,
    v_stride: usize,
) bool {
    if (width == 0 or width % 128 != 0 or height == 0) return false;
    const chroma_width: usize = width / 2;
    if (!planeFits(y, y_stride, width, height)) return false;
    if (!planeFits(u, u_stride, chroma_width, height)) return false;
    if (!planeFits(v, v_stride, chroma_width, height)) return false;
    const blocks = @as(u64, width) * height / 32;
    return blocks * 65 + 3 <= std.math.maxInt(i32);
}

/// Packs `samples.len` digits (each `sample - base`, all below 10) into
/// radix-10 lanes: lane i is `sum((sample[i + k*m] - base) * 10^k)` with
/// m = len/8. Writes the low byte of every lane, then the second, then the
/// third, then the 3-bit trailer (one byte for two lanes, three for eight).
fn packRadix10Digits(samples: []const u8, base: u8, out: []u8) void {
    const m = samples.len / 8;
    var lanes: [8]u32 = @splat(0);
    for (0..m) |i| {
        var val: u32 = 0;
        for (0..8) |k| {
            val += @as(u32, samples[i + k * m] - base) * pow10[k];
        }
        lanes[i] = val;
    }
    var pos: usize = 0;
    for (0..3) |b| {
        for (0..m) |i| {
            out[pos] = @truncate(lanes[i] >> @intCast(b * 8));
            pos += 1;
        }
    }
    var trailer: u32 = 0;
    for (0..m) |i| {
        trailer |= ((lanes[i] >> 24) & 0x07) << @intCast(i * 3);
    }
    const trailer_bytes: usize = if (m == 8) 3 else 1;
    for (0..trailer_bytes) |b| {
        out[pos] = @truncate(trailer >> @intCast(b * 8));
        pos += 1;
    }
}

/// Inverse of `packRadix10Digits`. Rejects nonzero spare trailer bits (two
/// lanes) and lane values of 100,000,000 or more. `samples` receives
/// `base + digit` with wrapping addition, like the C decoder.
fn unpackRadix10Digits(in: []const u8, base: u8, samples: []u8) bool {
    const m = samples.len / 8;
    const trailer_bytes: usize = if (m == 8) 3 else 1;
    std.debug.assert(in.len >= 3 * m + trailer_bytes);
    var lanes: [8]u32 = @splat(0);
    var pos: usize = 0;
    for (0..3) |b| {
        for (0..m) |i| {
            lanes[i] |= @as(u32, in[pos]) << @intCast(b * 8);
            pos += 1;
        }
    }
    var trailer: u32 = 0;
    for (0..trailer_bytes) |b| {
        trailer |= @as(u32, in[pos]) << @intCast(b * 8);
        pos += 1;
    }
    if (m == 2 and (trailer & 0xC0) != 0) return false;
    for (0..m) |i| {
        lanes[i] |= ((trailer >> @intCast(i * 3)) & 0x07) << 24;
        if (lanes[i] >= 100_000_000) return false;
        var val = lanes[i];
        for (0..8) |k| {
            const digit: u8 = @intCast(val % 10);
            val /= 10;
            samples[i + k * m] = base +% digit;
        }
    }
    return true;
}

/// Mode selection statistics for one block.
const BlockStats = struct {
    all_eq_pred: bool,
    all_const: bool,
    fits_2bit: bool,
    fits_4bit: bool,
    min_val: u8,
    max_val: u8,
};

/// Signed byte difference `s[i] - p[i]` interpreted as int8, like the C cast.
fn diff8(s: u8, p: u8) i8 {
    return @bitCast(s -% p);
}

fn analyzeBlock(s: []const u8, p: []const u8) BlockStats {
    var st: BlockStats = .{
        .all_eq_pred = true,
        .all_const = true,
        .fits_2bit = true,
        .fits_4bit = true,
        .min_val = s[0],
        .max_val = s[0],
    };
    const first = s[0];
    for (s, p) |sv, pv| {
        if (sv != pv) st.all_eq_pred = false;
        if (sv != first) st.all_const = false;
        if (sv < st.min_val) st.min_val = sv;
        if (sv > st.max_val) st.max_val = sv;
        const diff = diff8(sv, pv);
        if (diff < -2 or diff > 1) st.fits_2bit = false;
        if (diff < -8 or diff > 7) st.fits_4bit = false;
    }
    return st;
}

/// Encodes one non-split block of 64 or 16 samples into `out` (at least
/// `max_block_bytes` long) and reports the single-byte tag it used.
fn encodeSimpleBlock(
    codec: LosslessCodec,
    s: []const u8,
    p: []const u8,
    out: []u8,
    out_tag: *u8,
) usize {
    const st = analyzeBlock(s, p);
    const n = s.len;
    const q = n / 4;
    const h = n / 2;
    const allow_base = codec != .l1;
    const allow_radix = codec == .l3 or codec == .t3 or codec == .t4;

    if (st.all_eq_pred) {
        out[0] = 0;
        out_tag.* = 0;
        return 1;
    }
    if (st.all_const) {
        out[0] = 1;
        out[1] = s[0];
        out_tag.* = 1;
        return 2;
    }
    if (st.fits_2bit) {
        out[0] = 2;
        for (0..q) |i| {
            const d0: u8 = @intCast(diff8(s[i], p[i]) + 2);
            const d1: u8 = @intCast(diff8(s[i + q], p[i + q]) + 2);
            const d2: u8 = @intCast(diff8(s[i + 2 * q], p[i + 2 * q]) + 2);
            const d3: u8 = @intCast(diff8(s[i + 3 * q], p[i + 3 * q]) + 2);
            out[1 + i] = (d0 & 3) | ((d1 & 3) << 2) | ((d2 & 3) << 4) | ((d3 & 3) << 6);
        }
        out_tag.* = 2;
        return 1 + q;
    }
    const range = st.max_val - st.min_val;
    if (allow_radix and range <= 9) {
        const base: u8 = if (st.min_val > 246) 246 else st.min_val;
        const tag = base + 9;
        out[0] = tag;
        packRadix10Digits(s, base, out[1..]);
        out_tag.* = tag;
        return if (n == block_samples) 28 else 8;
    }
    if (st.fits_4bit) {
        out[0] = 4;
        for (0..h) |i| {
            const lo: u8 = @intCast(diff8(s[i], p[i]) + 8);
            const hi: u8 = @intCast(diff8(s[i + h], p[i + h]) + 8);
            out[1 + i] = (lo & 0x0F) | ((hi & 0x0F) << 4);
        }
        out_tag.* = 4;
        return 1 + h;
    }
    if (allow_base and range <= 15) {
        out[0] = 5;
        out[1] = st.min_val;
        for (0..h) |i| {
            const lo = s[i] - st.min_val;
            const hi = s[i + h] - st.min_val;
            out[2 + i] = (lo & 0x0F) | ((hi & 0x0F) << 4);
        }
        out_tag.* = 5;
        return 2 + h;
    }
    out[0] = 8;
    @memcpy(out[1..][0..n], s);
    out_tag.* = 8;
    return 1 + n;
}

/// Encodes one 64-sample top-level block, replacing a literal with a 4-group
/// split when the groups together cost less than 65 bytes.
fn encodeTopBlock(
    codec: LosslessCodec,
    s: []const u8,
    p: []const u8,
    out: []u8,
    out_tag: *u8,
) usize {
    var tag: u8 = 0;
    const cost = encodeSimpleBlock(codec, s, p, out, &tag);
    if (tag == 8 and codec != .l1) {
        var split_buf: [max_split_bytes]u8 = undefined;
        split_buf[0] = if (codec == .l2) split_tag_l2 else split_tag_l3;
        var pos: usize = 1;
        for (0..4) |g| {
            var group_tag: u8 = 0;
            pos += encodeSimpleBlock(
                codec,
                s[g * group_samples ..][0..group_samples],
                p[g * group_samples ..][0..group_samples],
                split_buf[pos..],
                &group_tag,
            );
        }
        if (pos < 1 + block_samples) {
            @memcpy(out[0..pos], split_buf[0..pos]);
            out_tag.* = split_buf[0];
            return pos;
        }
    }
    out_tag.* = tag;
    return cost;
}

/// Encodes one plane row by row, predicting from the previous row (zero on the
/// first). With `out == null` it only measures, advancing `io_pos` by the exact
/// encoded size; otherwise it writes into `out` and fails with
/// error.BufferTooSmall when the output cannot hold the next block.
fn encodePlane(
    codec: LosslessCodec,
    plane: []const u8,
    stride: usize,
    width: u16,
    height: u16,
    out: ?[]u8,
    io_pos: *usize,
) Status!void {
    const out_cap: usize = if (out) |o| o.len else std.math.maxInt(usize);
    const blocks_per_row: usize = @as(usize, width) / block_samples;
    const zero_row = filled(block_samples, 0);
    const is_t4 = codec == .t4;
    var max_run: u8 = max_run_t4;
    if (blocks_per_row < max_run) max_run = @intCast(blocks_per_row);

    var prev_tags: []u8 = &.{};
    var cur_tags: []u8 = &.{};
    var blk_bufs: []u8 = &.{};
    var lens: []usize = &.{};
    defer scratchAllocator().free(prev_tags);
    defer scratchAllocator().free(cur_tags);
    defer scratchAllocator().free(blk_bufs);
    defer scratchAllocator().free(lens);
    if (is_t4) {
        prev_tags = try scratchAllocator().alloc(u8, blocks_per_row);
        cur_tags = try scratchAllocator().alloc(u8, blocks_per_row);
        blk_bufs = try scratchAllocator().alloc(u8, blocks_per_row * (max_block_bytes + 4));
        lens = try scratchAllocator().alloc(usize, blocks_per_row);
        @memset(prev_tags, 0);
        @memset(cur_tags, 0);
    }

    var r: u16 = 0;
    while (r < height) : (r += 1) {
        const row = plane[@as(usize, r) * stride ..];
        const pred_row: ?[]const u8 = if (r > 0) plane[@as(usize, r - 1) * stride ..] else null;

        if (!is_t4) {
            for (0..blocks_per_row) |c| {
                var tmp: [max_block_bytes]u8 = undefined;
                var tag: u8 = 0;
                const s = row[c * block_samples ..][0..block_samples];
                const p = if (pred_row) |pr| pr[c * block_samples ..][0..block_samples] else zero_row[0..];
                const len = encodeTopBlock(codec, s, p, &tmp, &tag);
                if (io_pos.* + len > out_cap) return error.BufferTooSmall;
                if (out) |o| @memcpy(o[io_pos.*..][0..len], tmp[0..len]);
                io_pos.* += len;
            }
            continue;
        }

        // T4: encode the row into per-block buffers, then coalesce vertical
        // decimal runs whose tag matches the same column on the previous row.
        for (0..blocks_per_row) |c| {
            const s = row[c * block_samples ..][0..block_samples];
            const p = if (pred_row) |pr| pr[c * block_samples ..][0..block_samples] else zero_row[0..];
            const blk = blk_bufs[c * (max_block_bytes + 4) ..][0 .. max_block_bytes + 4];
            lens[c] = encodeTopBlock(codec, s, p, blk[0..max_block_bytes], &cur_tags[c]);
        }
        var c: usize = 0;
        while (c < blocks_per_row) {
            var run: usize = 0;
            while (c + run < blocks_per_row and run < max_run) {
                const ct = cur_tags[c + run];
                const pt = prev_tags[c + run];
                if (ct >= 9 and ct == pt) {
                    run += 1;
                } else {
                    break;
                }
            }
            if (run >= 2) {
                const total = 2 + 27 * run;
                if (io_pos.* + total > out_cap) return error.BufferTooSmall;
                if (out) |o| {
                    o[io_pos.*] = run_tag_t4;
                    o[io_pos.* + 1] = @intCast(run);
                }
                io_pos.* += 2;
                for (0..run) |k| {
                    if (out) |o| {
                        const payload = blk_bufs[(c + k) * (max_block_bytes + 4) ..][1..28];
                        @memcpy(o[io_pos.*..][0..27], payload);
                    }
                    io_pos.* += 27;
                }
                c += run;
            } else {
                const len = lens[c];
                if (io_pos.* + len > out_cap) return error.BufferTooSmall;
                if (out) |o| {
                    const blk = blk_bufs[c * (max_block_bytes + 4) ..];
                    @memcpy(o[io_pos.*..][0..len], blk[0..len]);
                }
                io_pos.* += len;
                c += 1;
            }
        }
        @memcpy(prev_tags, cur_tags);
    }
}

/// Encodes one strip of planar 8-bit 4:2:2 with a native lossless codec and
/// returns the encoded length, which never exceeds `out.len`.
///
/// Fails with error.Invalid for an unknown codec, a strip ID outside 0..8 or
/// an invalid layout, and with error.BufferTooSmall (leaving `out` untouched)
/// when `out` cannot hold the stream. Input and output must not overlap.
pub fn encode(codec: LosslessCodec, strip_id: u8, strip: Strip, out: []u8) Status!usize {
    if (strip_id >= geometry.strips_1080p or
        !validLayout(strip.width, strip.height, strip.y, strip.u, strip.v, strip.y_stride, strip.u_stride, strip.v_stride))
    {
        return error.Invalid;
    }
    const magic = codecMagic(codec);
    if (magic[0] == 0) return error.Invalid;
    if (out.len < 3) return error.BufferTooSmall;

    const worst: usize = @intCast(@as(u64, strip.width) * strip.height / 32 * 65 + 3);
    if (out.len < worst) {
        // Measure the compact stream first so a short buffer is rejected
        // before anything is written.
        var required: usize = 3;
        const planes = [_][]const u8{ strip.y, strip.u, strip.v };
        const strides = [_]usize{ strip.y_stride, strip.u_stride, strip.v_stride };
        for (0..3) |i| {
            const width: u16 = if (i == 0) strip.width else strip.width / 2;
            try encodePlane(codec, planes[i], strides[i], width, strip.height, null, &required);
        }
        if (out.len < required) return error.BufferTooSmall;
    }

    out[0] = magic[0];
    out[1] = magic[1];
    out[2] = strip_id;
    var pos: usize = 3;
    const chroma_width = strip.width / 2;
    try encodePlane(codec, strip.y, strip.y_stride, strip.width, strip.height, out, &pos);
    try encodePlane(codec, strip.u, strip.u_stride, chroma_width, strip.height, out, &pos);
    try encodePlane(codec, strip.v, strip.v_stride, chroma_width, strip.height, out, &pos);
    return pos;
}

/// Zeros every declared pixel row of the strip (6.6 partial-output discard).
fn zeroStrip(strip: StripMut) void {
    const chroma_width: usize = strip.width / 2;
    var r: u16 = 0;
    while (r < strip.height) : (r += 1) {
        @memset(strip.y[@as(usize, r) * strip.y_stride ..][0..strip.width], 0);
        @memset(strip.u[@as(usize, r) * strip.u_stride ..][0..chroma_width], 0);
        @memset(strip.v[@as(usize, r) * strip.v_stride ..][0..chroma_width], 0);
    }
}

/// Decodes one non-split block. Returns false on truncation, unknown tags or
/// invalid radix payloads.
fn decodeSimpleBlock(
    codec: LosslessCodec,
    tag: u8,
    in: []const u8,
    io_pos: *usize,
    pred: []const u8,
    dst: []u8,
) bool {
    const n = dst.len;
    const q = n / 4;
    const h = n / 2;
    const allow_base = codec != .l1;
    const allow_radix = codec == .l3 or codec == .t3 or codec == .t4;

    if (tag == 0) {
        @memcpy(dst, pred);
        return true;
    }
    if (tag == 1) {
        if (in.len - io_pos.* < 1) return false;
        @memset(dst, in[io_pos.*]);
        io_pos.* += 1;
        return true;
    }
    if (tag == 2) {
        if (in.len - io_pos.* < q) return false;
        for (0..q) |i| {
            const byte = in[io_pos.*];
            io_pos.* += 1;
            dst[i] = pred[i] +% ((byte & 3) -% 2);
            dst[i + q] = pred[i + q] +% (((byte >> 2) & 3) -% 2);
            dst[i + 2 * q] = pred[i + 2 * q] +% (((byte >> 4) & 3) -% 2);
            dst[i + 3 * q] = pred[i + 3 * q] +% (((byte >> 6) & 3) -% 2);
        }
        return true;
    }
    if (tag == 4) {
        if (in.len - io_pos.* < h) return false;
        for (0..h) |i| {
            const byte = in[io_pos.*];
            io_pos.* += 1;
            dst[i] = pred[i] +% ((byte & 0x0F) -% 8);
            dst[i + h] = pred[i + h] +% (((byte >> 4) & 0x0F) -% 8);
        }
        return true;
    }
    if (tag == 5 and allow_base) {
        if (in.len - io_pos.* < 1 + h) return false;
        const base = in[io_pos.*];
        io_pos.* += 1;
        for (0..h) |i| {
            const byte = in[io_pos.*];
            io_pos.* += 1;
            dst[i] = base +% (byte & 0x0F);
            dst[i + h] = base +% ((byte >> 4) & 0x0F);
        }
        return true;
    }
    if (tag == 8) {
        if (in.len - io_pos.* < n) return false;
        @memcpy(dst, in[io_pos.*..][0..n]);
        io_pos.* += n;
        return true;
    }
    if (tag >= 9 and allow_radix) {
        const payload: usize = if (n == block_samples) 27 else 7;
        if (in.len - io_pos.* < payload) return false;
        const base = tag - 9;
        const ok = unpackRadix10Digits(in[io_pos.*..], base, dst);
        io_pos.* += payload;
        return ok;
    }
    return false;
}

/// Decodes one plane row by row. Returns false on any malformed input; the
/// caller discards the partial output.
fn decodePlane(
    codec: LosslessCodec,
    in: []const u8,
    io_pos: *usize,
    plane: []u8,
    stride: usize,
    width: u16,
    height: u16,
) bool {
    const blocks_per_row: usize = @as(usize, width) / block_samples;
    const zero_row = filled(block_samples, 0);
    const is_t4 = codec == .t4;
    const is_l2 = codec == .l2;
    const is_l3_family = codec == .l3 or codec == .t3 or codec == .t4;

    var prev_tags: []u8 = &.{};
    var cur_tags: []u8 = &.{};
    defer scratchAllocator().free(prev_tags);
    defer scratchAllocator().free(cur_tags);
    if (is_t4) {
        // Scratch allocation failure maps to Invalid like the C oracle.
        prev_tags = scratchAllocator().alloc(u8, blocks_per_row) catch return false;
        cur_tags = scratchAllocator().alloc(u8, blocks_per_row) catch return false;
        @memset(prev_tags, 0);
        @memset(cur_tags, 0);
    }

    var r: u16 = 0;
    while (r < height) : (r += 1) {
        const row = plane[@as(usize, r) * stride ..];
        const pred_row: ?[]const u8 = if (r > 0) plane[@as(usize, r - 1) * stride ..] else null;
        var c: usize = 0;

        while (c < blocks_per_row) {
            if (io_pos.* >= in.len) return false;
            const tag = in[io_pos.*];
            io_pos.* += 1;

            if (is_t4 and tag == run_tag_t4) {
                if (io_pos.* >= in.len) return false;
                const count = in[io_pos.*];
                io_pos.* += 1;
                var max_k: u8 = max_run_t4;
                if (blocks_per_row < max_k) max_k = @intCast(blocks_per_row);
                if (count < 2 or count > max_k or c + @as(usize, count) > blocks_per_row) {
                    return false;
                }
                if (in.len - io_pos.* < 27 * @as(usize, count)) return false;
                var k: u8 = 0;
                while (k < count) : (k += 1) {
                    const ptag = prev_tags[c + k];
                    if (ptag < 9) return false;
                    const base = ptag - 9;
                    if (!unpackRadix10Digits(in[io_pos.*..], base, row[(c + k) * block_samples ..][0..block_samples])) {
                        return false;
                    }
                    io_pos.* += 27;
                    cur_tags[c + k] = ptag;
                }
                c += count;
                continue;
            }

            const pred = if (pred_row) |pr| pr[c * block_samples ..][0..block_samples] else zero_row[0..];
            const dst = row[c * block_samples ..][0..block_samples];

            if ((is_l2 and tag == split_tag_l2) or (is_l3_family and tag == split_tag_l3)) {
                for (0..4) |g| {
                    if (io_pos.* >= in.len) return false;
                    const group_tag = in[io_pos.*];
                    io_pos.* += 1;
                    // Nested splits are invalid.
                    if ((is_l2 and group_tag == split_tag_l2) or
                        (is_l3_family and group_tag == split_tag_l3))
                    {
                        return false;
                    }
                    if (!decodeSimpleBlock(
                        codec,
                        group_tag,
                        in,
                        io_pos,
                        pred[g * group_samples ..][0..group_samples],
                        dst[g * group_samples ..][0..group_samples],
                    )) {
                        return false;
                    }
                }
                if (is_t4) cur_tags[c] = 0;
                c += 1;
                continue;
            }

            if (!decodeSimpleBlock(codec, tag, in, io_pos, pred, dst)) return false;
            if (is_t4) cur_tags[c] = if (tag >= 9) tag else 0;
            c += 1;
        }
        if (is_t4) @memcpy(prev_tags, cur_tags);
    }
    return true;
}

/// Decodes one strip into caller-owned planes.
///
/// Fails with error.Invalid, after zeroing every declared output row, for a
/// wrong magic (codec mismatch), wrong strip ID, unknown tag, truncation,
/// trailing data, nonzero spare bits, invalid lanes or a T4 run without an
/// eligible prior decimal tag. An invalid output layout or strip ID is
/// rejected before anything is written.
pub fn decode(
    codec: LosslessCodec,
    expected_strip_id: u8,
    in: []const u8,
    out_strip: StripMut,
) Status!void {
    if (expected_strip_id >= geometry.strips_1080p or
        !validLayout(
            out_strip.width,
            out_strip.height,
            out_strip.y,
            out_strip.u,
            out_strip.v,
            out_strip.y_stride,
            out_strip.u_stride,
            out_strip.v_stride,
        ))
    {
        return error.Invalid;
    }
    const magic = codecMagic(codec);
    if (magic[0] == 0 or in.len < 3 or
        in[0] != magic[0] or in[1] != magic[1] or in[2] != expected_strip_id)
    {
        zeroStrip(out_strip);
        return error.Invalid;
    }

    var pos: usize = 3;
    const chroma_width = out_strip.width / 2;
    const ok = decodePlane(codec, in, &pos, out_strip.y, out_strip.y_stride, out_strip.width, out_strip.height) and
        decodePlane(codec, in, &pos, out_strip.u, out_strip.u_stride, chroma_width, out_strip.height) and
        decodePlane(codec, in, &pos, out_strip.v, out_strip.v_stride, chroma_width, out_strip.height) and
        pos == in.len;
    if (!ok) {
        // Section 6.6: discard partial output on failure.
        zeroStrip(out_strip);
        return error.Invalid;
    }
}

// ---------------------------------------------------------------------------
// Tests: ported from tests/unit/test_codec.c and the codec half of
// tests/unit/test_fixtures.c, plus radix packing vectors.

/// Compile-time byte array of `n` copies of `val`. Zig 0.17 has no `**`
/// repeat operator.
fn filled(comptime n: usize, comptime val: u8) [n]u8 {
    return @splat(val);
}

test "radix-10 packing writes lane bytes then the trailer" {
    // 16 samples: two lanes, 3 bytes each plus a one-byte trailer.
    var samples = filled(16, 0);
    var packed_bytes: [7]u8 = undefined;
    packRadix10Digits(&samples, 0, &packed_bytes);
    try std.testing.expectEqualSlices(u8, &[_]u8{ 0, 0, 0, 0, 0, 0, 0 }, &packed_bytes);

    // Lane i collects samples i, i+2, i+4, ...; sample 2 is lane 0's 10^1 digit.
    samples[2] = 1;
    packRadix10Digits(&samples, 0, &packed_bytes);
    try std.testing.expectEqualSlices(u8, &[_]u8{ 10, 0, 0, 0, 0, 0, 0 }, &packed_bytes);

    // Lane 0 = 99,999,999 = 0x05F5E0FF: the lane bytes are written plane by
    // plane (byte 0 of both lanes, then byte 1, then byte 2), and the trailer
    // carries the top 3 bits of each lane (5 for lane 0).
    samples = filled(16, 0);
    for ([_]usize{ 0, 2, 4, 6, 8, 10, 12, 14 }) |i| samples[i] = 9;
    packRadix10Digits(&samples, 0, &packed_bytes);
    try std.testing.expectEqualSlices(
        u8,
        &[_]u8{ 0xFF, 0x00, 0xE0, 0x00, 0xF5, 0x00, 0x05 },
        &packed_bytes,
    );
}

test "radix-10 round trip for 16 and 64 samples" {
    var prng = std.Random.DefaultPrng.init(0x5052_4953_4D43_4F44);
    const random = prng.random();
    for ([_]usize{ 16, 64 }) |n| {
        var samples: [64]u8 = undefined;
        for (0..n) |i| samples[i] = 100 + random.int(u8) % 10;
        var packed_bytes: [28]u8 = undefined;
        packRadix10Digits(samples[0..n], 100, &packed_bytes);
        var back = filled(64, 0);
        try std.testing.expect(unpackRadix10Digits(&packed_bytes, 100, back[0..n]));
        try std.testing.expectEqualSlices(u8, samples[0..n], back[0..n]);
    }
}

test "radix-10 unpack rejects spare bits and lane overflow" {
    var samples = filled(16, 0);
    // Two-lane trailer uses 6 of 8 bits; 0xC0 sets the spare ones.
    const bad_spare = [_]u8{ 0, 0, 0, 0, 0, 0, 0xC0, 0 };
    try std.testing.expect(!unpackRadix10Digits(&bad_spare, 0, &samples));

    // Eight-lane trailer is fully used; all-ones yields lanes >= 100,000,000.
    var bad_lane = filled(27, 0xFF);
    var block = filled(64, 0);
    try std.testing.expect(!unpackRadix10Digits(&bad_lane, 0, &block));
    var ok_lane = filled(27, 0);
    ok_lane[26] = 0x00;
    try std.testing.expect(unpackRadix10Digits(&ok_lane, 0, &block));
    try std.testing.expectEqualSlices(u8, &(filled(64, 0)), &block);
}

test "native codec fixture streams match literal bytes" {
    // From test_fixtures.c: constant first row, predictor-copy second row,
    // plane order Y then U then V, strip ID 2.
    const streams = [5][15]u8{
        .{ 'L', '1', 2, 1, 40, 1, 40, 0, 0, 1, 50, 0, 1, 60, 0 },
        .{ 'L', '2', 2, 1, 40, 1, 40, 0, 0, 1, 50, 0, 1, 60, 0 },
        .{ 'L', '3', 2, 1, 40, 1, 40, 0, 0, 1, 50, 0, 1, 60, 0 },
        .{ 'T', '3', 2, 1, 40, 1, 40, 0, 0, 1, 50, 0, 1, 60, 0 },
        .{ 'T', '4', 2, 1, 40, 1, 40, 0, 0, 1, 50, 0, 1, 60, 0 },
    };
    const codecs = [5]LosslessCodec{ .l1, .l2, .l3, .t3, .t4 };
    const y = filled(256, 40);
    const u = filled(128, 50);
    const v = filled(128, 60);
    const src = Strip{
        .width = 128,
        .height = 2,
        .y = &y,
        .u = &u,
        .v = &v,
        .y_stride = 128,
        .u_stride = 64,
        .v_stride = 64,
    };
    var dy = filled(256, 0xAA);
    var du = filled(128, 0xAA);
    var dv = filled(128, 0xAA);
    const dst = StripMut{
        .width = 128,
        .height = 2,
        .y = &dy,
        .u = &du,
        .v = &dv,
        .y_stride = 128,
        .u_stride = 64,
        .v_stride = 64,
    };

    for (streams, codecs) |expected, codec| {
        var enc: [1024]u8 = undefined;
        const len = try encode(codec, 2, src, &enc);
        try std.testing.expectEqual(@as(usize, 15), len);
        try std.testing.expectEqualSlices(u8, &expected, enc[0..len]);
        try decode(codec, 2, &expected, dst);
        try std.testing.expectEqualSlices(u8, &y, &dy);
        try std.testing.expectEqualSlices(u8, &u, &du);
        try std.testing.expectEqualSlices(u8, &v, &dv);
    }
}

/// Fills one 16-row 1080p strip with blocks that exercise every encoder mode:
/// predictor copy, constant, 2-bit, radix near 255, vertical decimal runs,
/// base+4-bit, a split candidate, and literals.
fn fillMixedStrip(y: []u8, u: []u8, v: []u8, w: u16, h: u16) void {
    const cw: usize = w / 2;
    var r: u16 = 0;
    while (r < h) : (r += 1) {
        var c: u16 = 0;
        while (c < w) : (c += 1) {
            const blk: usize = c / 64;
            const val: u8 = switch (blk) {
                0 => 0,
                1 => 123,
                2 => @intCast(100 + (r & 1) + @intFromBool((c & 3) != 0)),
                3 => @intCast(248 + (c + r) % 8),
                4, 5, 6 => @intCast(50 + (c * 3 + r * 7) % 10),
                7 => @intCast(10 + (c + r * 3) % 15),
                8 => if ((c & 63) >= 16 and (c & 63) < 32) @truncate(c *% 73 +% r *% 41) else 200,
                else => @truncate(c *% 193 +% r *% 97 +% blk *% 31),
            };
            y[@as(usize, r) * w + c] = val;
        }
        c = 0;
        while (c < cw) : (c += 1) {
            const cc: u16 = @intCast(c);
            const blk: usize = c / 64;
            u[@as(usize, r) * cw + c] = if (blk < 4)
                @intCast(120 + (cc * 5 + r) % 9)
            else
                @truncate(cc *% 29 +% r *% 17);
            v[@as(usize, r) * cw + c] = @intCast(128 + (blk * 7 + r) % 6);
        }
    }
}

test "all codecs round trip a mixed strip and T4 beats T3" {
    const w: u16 = 1920;
    const h: u16 = 16;
    const cw: usize = w / 2;
    const y = try allocator.alloc(u8, @as(usize, w) * h);
    defer allocator.free(y);
    const u = try allocator.alloc(u8, cw * h);
    defer allocator.free(u);
    const v = try allocator.alloc(u8, cw * h);
    defer allocator.free(v);
    const dy = try allocator.alloc(u8, @as(usize, w) * h);
    defer allocator.free(dy);
    const du = try allocator.alloc(u8, cw * h);
    defer allocator.free(du);
    const dv = try allocator.alloc(u8, cw * h);
    defer allocator.free(dv);
    const enc = try allocator.alloc(u8, geometry.t3_max_strip_bytes);
    defer allocator.free(enc);

    fillMixedStrip(y, u, v, w, h);
    const src = Strip{
        .width = w,
        .height = h,
        .y = y,
        .u = u,
        .v = v,
        .y_stride = w,
        .u_stride = cw,
        .v_stride = cw,
    };
    const dst = StripMut{
        .width = w,
        .height = h,
        .y = dy,
        .u = du,
        .v = dv,
        .y_stride = w,
        .u_stride = cw,
        .v_stride = cw,
    };

    const codecs = [5]LosslessCodec{ .l1, .l2, .l3, .t3, .t4 };
    var sizes = @as([5]usize, @splat(0));
    for (codecs, 0..) |codec, i| {
        const len = try encode(codec, 0, src, enc);
        sizes[i] = len;
        @memset(dy, 0xAA);
        @memset(du, 0xAA);
        @memset(dv, 0xAA);
        try decode(codec, 0, enc[0..len], dst);
        try std.testing.expectEqualSlices(u8, y, dy);
        try std.testing.expectEqualSlices(u8, u, du);
        try std.testing.expectEqualSlices(u8, v, dv);
    }
    // T4's vertical runs must save bytes over T3 on this data.
    try std.testing.expect(sizes[4] < sizes[3]);
}

test "lossless decoder rejects malformed streams" {
    const w: u16 = 256;
    const h: u16 = 4;
    const cw: usize = w / 2;
    var y = filled(256 * 4, 0);
    const u = filled(128 * 4, 50);
    const v = filled(128 * 4, 60);
    // Decimal-run friendly luma: range at most 7 per block.
    for (0..h) |r| {
        for (0..w) |c| y[r * w + c] = @intCast(100 + (c + r) % 8);
    }
    const src = Strip{
        .width = w,
        .height = h,
        .y = &y,
        .u = &u,
        .v = &v,
        .y_stride = w,
        .u_stride = cw,
        .v_stride = cw,
    };
    var dy = filled(256 * 4, 0);
    var du = filled(128 * 4, 0);
    var dv = filled(128 * 4, 0);
    const dst = StripMut{
        .width = w,
        .height = h,
        .y = &dy,
        .u = &du,
        .v = &dv,
        .y_stride = w,
        .u_stride = cw,
        .v_stride = cw,
    };

    var enc: [8192]u8 = undefined;
    const len = try encode(.l3, 0, src, &enc);

    // Cross-codec magic rejection (L3 stream fed to the T3 decoder).
    try std.testing.expectError(error.Invalid, decode(.t3, 0, enc[0..len], dst));
    // Wrong strip ID.
    try std.testing.expectError(error.Invalid, decode(.l3, 1, enc[0..len], dst));
    // Truncation.
    try std.testing.expectError(error.Invalid, decode(.l3, 0, enc[0 .. len - 1], dst));
    // Trailing byte.
    enc[len] = 0;
    try std.testing.expectError(error.Invalid, decode(.l3, 0, enc[0 .. len + 1], dst));

    // T4 run tag on row 0 has no prior decimal tag: reject and zero output.
    const bad_t4 = [_]u8{ 'T', '4', 0, 3, 2 } ++ filled(64 - 5, 0);
    @memset(&dy, 0xFF);
    try std.testing.expectError(error.Invalid, decode(.t4, 0, &bad_t4, dst));
    try std.testing.expectEqual(@as(u8, 0), dy[0]);

    // Nonzero spare bits in a 16-sample radix-10 block inside an L3 split.
    const bad_spare = [_]u8{ 'L', '3', 0, 6, 9, 0, 0, 0, 0, 0, 0, 0xC0 } ++ filled(128 - 12, 0);
    try std.testing.expectError(error.Invalid, decode(.l3, 0, &bad_spare, dst));

    // Nested split inside L2 (outer tag 16, inner tag 16).
    const bad_nest = [_]u8{ 'L', '2', 0, 16, 16 } ++ filled(128 - 5, 0);
    try std.testing.expectError(error.Invalid, decode(.l2, 0, &bad_nest, dst));

    // Lane value >= 100,000,000 in a 64-sample radix-10 block.
    var bad_lane = filled(128, 0);
    bad_lane[0] = 'L';
    bad_lane[1] = '3';
    bad_lane[3] = 9;
    @memset(bad_lane[4..][0..27], 0xFF);
    try std.testing.expectError(error.Invalid, decode(.l3, 0, &bad_lane, dst));

    // A T4 run count below 2 is invalid even with prior decimal tags.
    const bad_count = [_]u8{ 'T', '4', 0, 3, 1 } ++ filled(64 - 5, 0);
    try std.testing.expectError(error.Invalid, decode(.t4, 0, &bad_count, dst));
}

test "invalid layout leaves output untouched" {
    var y = filled(256, 0x42);
    const u = filled(128, 0);
    const v = filled(128, 0);
    var encoded = filled(1024, 0xA5);
    const before = encoded;

    var src = Strip{
        .width = 128,
        .height = 2,
        .y = &y,
        .u = &u,
        .v = &v,
        .y_stride = 127, // below the plane width
        .u_stride = 64,
        .v_stride = 64,
    };
    try std.testing.expectError(error.Invalid, encode(.l2, 0, src, &encoded));
    try std.testing.expectEqualSlices(u8, &before, &encoded);

    src.y_stride = 128;
    src.height = 0;
    try std.testing.expectError(error.Invalid, encode(.l2, 0, src, &encoded));
    src.height = 2;
    src.u_stride = std.math.maxInt(usize);
    try std.testing.expectError(error.Invalid, encode(.l2, 0, src, &encoded));
    src.u_stride = 64;
    try std.testing.expectError(error.Invalid, encode(.l2, 9, src, &encoded));

    const dst = StripMut{
        .width = 128,
        .height = 2,
        .y = &y,
        .u = @constCast(&u),
        .v = @constCast(&v),
        .y_stride = 127,
        .u_stride = 64,
        .v_stride = 64,
    };
    const empty_stream = [_]u8{ 'L', '2', 0, 0, 0, 0, 0, 0, 0, 0, 0 };
    try std.testing.expectError(error.Invalid, decode(.l2, 0, &empty_stream, dst));
    try std.testing.expectEqualSlices(u8, &(filled(256, 0x42)), &y);
}

test "encode capacity is transactional" {
    const y = filled(128, 40);
    const u = filled(64, 50);
    const v = filled(64, 60);
    const src = Strip{
        .width = 128,
        .height = 1,
        .y = &y,
        .u = &u,
        .v = &v,
        .y_stride = 128,
        .u_stride = 64,
        .v_stride = 64,
    };
    var encoded = filled(32, 0xA5);
    const before = encoded;

    try std.testing.expectError(error.BufferTooSmall, encode(.l2, 0, src, encoded[0..10]));
    try std.testing.expectEqualSlices(u8, &before, &encoded);

    const len = try encode(.l2, 0, src, encoded[0..11]);
    try std.testing.expectEqual(@as(usize, 11), len);
}

test "encode rejects unknown codecs" {
    const y = filled(128, 0);
    const src = Strip{
        .width = 128,
        .height = 1,
        .y = &y,
        .u = &y,
        .v = &y,
        .y_stride = 128,
        .u_stride = 64,
        .v_stride = 64,
    };
    var out = filled(64, 0x5A);
    try std.testing.expectError(error.Invalid, encode(@fromBackingInt(@intCast(5)), 0, src, &out));
    try std.testing.expectEqualSlices(u8, &(filled(64, 0x5A)), &out);
}

test "T4 scratch allocation failure is clean" {
    const w: u16 = 512;
    const h: u16 = 4;
    const cw: usize = w / 2;
    var y: [512 * 4]u8 = undefined;
    for (&y, 0..) |*b, i| b.* = @truncate(i *% 7 +% (i / 512) *% 3);
    const u = filled(256 * 4, 60);
    const v = filled(256 * 4, 70);
    const src = Strip{
        .width = w,
        .height = h,
        .y = &y,
        .u = &u,
        .v = &v,
        .y_stride = w,
        .u_stride = cw,
        .v_stride = cw,
    };
    var enc = filled(4096, 0);
    const len = try encode(.t4, 0, src, &enc);

    // T4 encode takes four scratch allocations: fail each in turn.
    for (0..4) |fail_index| {
        var failing = std.testing.FailingAllocator.init(std.testing.allocator, .{ .fail_index = fail_index });
        setAllocatorForTesting(failing.allocator());
        defer setAllocatorForTesting(std.testing.allocator);
        try std.testing.expectError(error.OutOfMemory, encode(.t4, 0, src, &enc));
    }

    var dy = filled(512 * 4, 0);
    var du = filled(256 * 4, 0);
    var dv = filled(256 * 4, 0);
    const dst = StripMut{
        .width = w,
        .height = h,
        .y = &dy,
        .u = &du,
        .v = &dv,
        .y_stride = w,
        .u_stride = cw,
        .v_stride = cw,
    };
    // T4 decode takes two scratch allocations; failure maps to Invalid.
    for (0..2) |fail_index| {
        var failing = std.testing.FailingAllocator.init(std.testing.allocator, .{ .fail_index = fail_index });
        setAllocatorForTesting(failing.allocator());
        defer setAllocatorForTesting(std.testing.allocator);
        try std.testing.expectError(error.Invalid, decode(.t4, 0, enc[0..len], dst));
    }
}
