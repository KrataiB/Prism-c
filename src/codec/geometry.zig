//! Strip geometry, profile mapping, staggered refresh and the native lossless
//! codec registry (specification 6.1-6.4, 6.6). Ported from
//! src/codec/geometry.c and include/prism/codec.h.
//!
//! Everything here is a pure function over static tables: no allocation,
//! I/O or clocks.

const std = @import("std");
const protocol = @import("../protocol.zig");
const types = @import("../types.zig");

pub const Status = types.Status;
pub const GeometryId = protocol.GeometryId;
pub const CodecProfile = protocol.CodecProfile;

/// 1080p 4:2:2 picture size: 1920 luma columns, 1080 rows, 960 chroma
/// columns per plane (6.2, 6.3).
pub const width_1080p: u16 = 1920;
pub const height_1080p: u16 = 1080;
pub const chroma_width_1080p: u16 = 960;

/// Strips per 1080p picture (6.2).
pub const strips_1080p: u8 = 9;

/// Default staggered refresh period K (6.4).
pub const default_refresh_k: u8 = 8;

/// Maximum encoded strip size for L1, L2 and L3 (6.6): 3 + 144 * 60 * 65,
/// where 144 is the tallest standard-geometry strip and 60 the luma block
/// count per 1920-pixel row.
pub const l2_max_strip_bytes: usize = 561_603;

/// Maximum encoded strip size for T3 and T4 (6.6): 3 + 149 * 60 * 65, where
/// 149 is the tallest T3/T4 strip.
pub const t3_max_strip_bytes: usize = 581_103;

/// Native lossless codec registry (6.6). The numeric values match the C
/// registry; they are not carried on the wire, the strip header magic is.
pub const LosslessCodec = enum(u8) {
    l1 = 0,
    l2 = 1,
    l3 = 2,
    t3 = 3,
    t4 = 4,
    _,
};

/// Row span of one strip; `row_end` is exclusive.
pub const StripGeom = struct {
    row_start: u16,
    row_end: u16,
    height: u16,
};

/// Section 6.2 row boundaries for AVC, L1, L2 and L3.
const rows_standard = [strips_1080p + 1]u16{ 0, 16, 144, 288, 416, 544, 688, 816, 944, 1080 };

/// Section 6.2 row boundaries for T3 and T4: the same 16-row head and 24-row
/// tail with the middle redistributed.
const rows_t3_t4 = [strips_1080p + 1]u16{ 0, 16, 165, 313, 462, 610, 759, 907, 1056, 1080 };

/// Row span of strip `strip_id` for a 1080p picture (6.2). All planes share
/// these boundaries: planar 4:2:2 has full vertical chroma resolution.
///
/// Returns error.Invalid for a strip ID outside 0..8 or an unknown geometry.
pub fn stripGeom(geom_id: GeometryId, strip_id: u8) Status!StripGeom {
    if (strip_id >= strips_1080p) return error.Invalid;
    const table: *const [strips_1080p + 1]u16 = switch (geom_id) {
        .standard => &rows_standard,
        .t3_t4 => &rows_t3_t4,
        _ => return error.Invalid,
    };
    const start = table[strip_id];
    const end = table[strip_id + 1];
    return .{ .row_start = start, .row_end = end, .height = end - start };
}

/// Geometry table a codec profile uses (6.1, 6.2): T4 uses the T3/T4 table;
/// every other and unknown profile uses the standard table.
pub fn geometryForProfile(profile: CodecProfile) GeometryId {
    return switch (profile) {
        .t4 => .t3_t4,
        else => .standard,
    };
}

/// Section 6.3 line-alignment check: a nonzero strip count, an even picture
/// height and a known geometry table. For the 1080p nine-strip layout the
/// table must also cover [0, height].
///
/// Note: 6.2's T3/T4 boundaries include odd rows (165, 313, ...) although
/// 6.3 asks for even boundaries; the 6.2 table is kept as normative.
pub fn validateGeometry(geom_id: GeometryId, strip_count: u8, height: u16) bool {
    if (strip_count == 0 or (height & 1) != 0) return false;
    if (height == height_1080p and strip_count == strips_1080p) {
        const table: *const [strips_1080p + 1]u16 = switch (geom_id) {
            .standard => &rows_standard,
            .t3_t4 => &rows_t3_t4,
            _ => return false,
        };
        return table[0] == 0 and table[strips_1080p] == height;
    }
    return geom_id == .standard or geom_id == .t3_t4;
}

/// Section 6.4 staggered periodic refresh: strip `strip_id` is coded as IDR
/// at frame 0, when `frame_idx mod K = strip_id mod K` with K > 0, or when
/// the strip's bit is set in the latest authenticated FEEDBACK
/// stale_idr_mask. The mask has 64 bits, so strip IDs above 63 are only
/// refreshed by the periodic rule.
pub fn shouldCodeIdr(frame_idx: u32, strip_id: u8, refresh_k: u8, stale_idr_mask: u64) bool {
    if (frame_idx == 0) return true;
    if (refresh_k > 0 and frame_idx % @as(u32, refresh_k) == @as(u32, strip_id % refresh_k)) {
        return true;
    }
    if (strip_id < 64) {
        const bit: u6 = @intCast(strip_id);
        if ((stale_idr_mask >> bit) & 1 != 0) return true;
    }
    return false;
}

/// Worst-case encoded strip size for a native lossless codec (6.6): the
/// L-family bound for L1/L2/L3, the T-family bound for T3/T4, and zero for an
/// unknown codec.
pub fn losslessMaxBytes(codec: LosslessCodec) usize {
    return switch (codec) {
        .l1, .l2, .l3 => l2_max_strip_bytes,
        .t3, .t4 => t3_max_strip_bytes,
        _ => 0,
    };
}

// ---------------------------------------------------------------------------
// Tests: ported from tests/unit/test_codec.c (test_geometry_and_idr) plus
// table-integrity and registry cases.

test "strip geometry spans for the standard and T3/T4 tables" {
    const g0 = try stripGeom(.standard, 0);
    try std.testing.expectEqual(@as(u16, 0), g0.row_start);
    try std.testing.expectEqual(@as(u16, 16), g0.row_end);
    try std.testing.expectEqual(@as(u16, 16), g0.height);

    const g8 = try stripGeom(.standard, 8);
    try std.testing.expectEqual(@as(u16, 944), g8.row_start);
    try std.testing.expectEqual(@as(u16, 1080), g8.row_end);

    const t1 = try stripGeom(.t3_t4, 1);
    try std.testing.expectEqual(@as(u16, 16), t1.row_start);
    try std.testing.expectEqual(@as(u16, 165), t1.row_end);
    try std.testing.expectEqual(@as(u16, 149), t1.height);

    const t8 = try stripGeom(.t3_t4, 8);
    try std.testing.expectEqual(@as(u16, 1056), t8.row_start);
    try std.testing.expectEqual(@as(u16, 1080), t8.row_end);
    try std.testing.expectEqual(@as(u16, 24), t8.height);
}

test "strip geometry tables are contiguous and cover the picture" {
    for ([_]GeometryId{ .standard, .t3_t4 }) |geom| {
        var previous_end: u16 = 0;
        var total: usize = 0;
        for (0..strips_1080p) |b| {
            const g = try stripGeom(geom, @intCast(b));
            try std.testing.expectEqual(previous_end, g.row_start);
            try std.testing.expectEqual(g.row_end - g.row_start, g.height);
            previous_end = g.row_end;
            total += g.height;
        }
        try std.testing.expectEqual(height_1080p, previous_end);
        try std.testing.expectEqual(@as(usize, height_1080p), total);
    }
}

test "strip geometry rejects unknown strip and geometry IDs" {
    try std.testing.expectError(error.Invalid, stripGeom(.standard, strips_1080p));
    try std.testing.expectError(error.Invalid, stripGeom(.t3_t4, 255));
    try std.testing.expectError(error.Invalid, stripGeom(@fromBackingInt(@intCast(2)), 0));
    try std.testing.expectError(error.Invalid, stripGeom(@fromBackingInt(@intCast(255)), 3));
}

test "validateGeometry requires even heights and a known geometry" {
    try std.testing.expect(validateGeometry(.standard, 9, 1080));
    try std.testing.expect(validateGeometry(.t3_t4, 9, 1080));
    try std.testing.expect(!validateGeometry(.standard, 9, 1081));
    try std.testing.expect(!validateGeometry(.standard, 0, 1080));
    try std.testing.expect(!validateGeometry(@fromBackingInt(@intCast(7)), 9, 1080));
    try std.testing.expect(!validateGeometry(@fromBackingInt(@intCast(7)), 9, 720));
    try std.testing.expect(validateGeometry(.standard, 1, 720));
}

test "shouldCodeIdr follows the staggered refresh rule" {
    try std.testing.expect(shouldCodeIdr(0, 5, 8, 0));
    try std.testing.expect(shouldCodeIdr(3, 3, 8, 0));
    try std.testing.expect(!shouldCodeIdr(3, 4, 8, 0));
    try std.testing.expect(shouldCodeIdr(3, 4, 8, @as(u64, 1) << 4));
    // K = 0 disables periodic refresh; the stale mask still forces IDR.
    try std.testing.expect(!shouldCodeIdr(1, 2, 0, 0));
    try std.testing.expect(shouldCodeIdr(1, 2, 0, @as(u64, 1) << 2));
    // The 64-bit mask cannot address strip IDs at or above 64.
    try std.testing.expect(!shouldCodeIdr(1, 64, 0, std.math.maxInt(u64)));
    try std.testing.expect(shouldCodeIdr(1, 63, 0, @as(u64, 1) << 63));
}

test "losslessMaxBytes bounds and registry values" {
    try std.testing.expectEqual(@as(usize, 561_603), l2_max_strip_bytes);
    try std.testing.expectEqual(@as(usize, 581_103), t3_max_strip_bytes);
    try std.testing.expectEqual(@as(usize, 3 + 144 * 60 * 65), l2_max_strip_bytes);
    try std.testing.expectEqual(@as(usize, 3 + 149 * 60 * 65), t3_max_strip_bytes);

    try std.testing.expectEqual(l2_max_strip_bytes, losslessMaxBytes(.l1));
    try std.testing.expectEqual(l2_max_strip_bytes, losslessMaxBytes(.l2));
    try std.testing.expectEqual(l2_max_strip_bytes, losslessMaxBytes(.l3));
    try std.testing.expectEqual(t3_max_strip_bytes, losslessMaxBytes(.t3));
    try std.testing.expectEqual(t3_max_strip_bytes, losslessMaxBytes(.t4));
    try std.testing.expectEqual(@as(usize, 0), losslessMaxBytes(@fromBackingInt(@intCast(5))));
}

test "geometryForProfile maps T4 to the T3/T4 table" {
    try std.testing.expectEqual(GeometryId.t3_t4, geometryForProfile(.t4));
    for ([_]CodecProfile{ .raw, .avc_422, .hevc_422, .l3, .l2, @fromBackingInt(@intCast(0xE)) }) |profile| {
        try std.testing.expectEqual(GeometryId.standard, geometryForProfile(profile));
    }
}
