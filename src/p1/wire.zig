//! P1 strip wire format (specification section 5.1-5.3): 12-byte header,
//! original-fragment encoding and strip-local XOR parity with implicit zero
//! padding.
//!
//! Ported from src/p1/wire.c. Pure functions only: no sockets, no clocks, no
//! allocation. Buffers are caller-owned and borrowed for the duration of the
//! call.

const std = @import("std");
const protocol = @import("../protocol.zig");
const types = @import("../types.zig");
const bytes = @import("../bytes.zig");

pub const Status = types.Status;

pub const magic_0: u8 = protocol.p1_magic[0];
pub const magic_1: u8 = protocol.p1_magic[1];
pub const header_size: usize = protocol.p1_header_size;
pub const max_payload: usize = protocol.p1_max_payload;
pub const max_packet: usize = protocol.p1_max_packet;
pub const max_strips: u8 = protocol.p1_max_strips;
pub const max_strip_size: u32 = protocol.p1_max_strip_size;

/// Serialized header fields of one P1 packet (5.1).
pub const Header = struct {
    strip_id: u8,
    frag_idx: u8,
    picture_num: u32,
    strip_size: u32,
};

/// Number of original fragments for a coded strip of `strip_size` bytes
/// (5.3): ceil(S / 1390). Returns 0 when the size is invalid (0 or above
/// max_strip_size), which callers treat as a rejection.
pub fn fragCount(strip_size: u32) u8 {
    if (strip_size == 0 or strip_size > max_strip_size) return 0;
    return @intCast((strip_size + (max_payload - 1)) / max_payload);
}

/// Writes the 12-byte header to `pkt[0..header_size]`.
pub fn writeHeader(pkt: []u8, strip_id: u8, frag_idx: u8, picture_num: u32, strip_size: u32) void {
    std.debug.assert(pkt.len >= header_size);
    pkt[0] = magic_0;
    pkt[1] = magic_1;
    pkt[2] = strip_id;
    pkt[3] = frag_idx;
    bytes.writeBe32(pkt[4..8], picture_num);
    bytes.writeBe32(pkt[8..12], strip_size);
}

/// Parses a header from a complete packet. Returns null when the packet is
/// shorter than the header or the magic does not match; length, bounds and
/// strip-size consistency are the receiver's job (5.4).
pub fn parseHeader(pkt: []const u8) ?Header {
    if (pkt.len < header_size) return null;
    if (pkt[0] != magic_0 or pkt[1] != magic_1) return null;
    return .{
        .strip_id = pkt[2],
        .frag_idx = pkt[3],
        .picture_num = bytes.readBe32(pkt[4..8]),
        .strip_size = bytes.readBe32(pkt[8..12]),
    };
}

/// Length of the fragment payload for fragment `frag_idx` (0..N) of a strip
/// of `strip_size` bytes. Originals carry min(1390, S - 1390*i); parity
/// carries min(S, 1390). `frag_idx` must not exceed N.
pub fn payloadLen(strip_size: u32, frag_idx: u8) usize {
    const n = fragCount(strip_size);
    std.debug.assert(n != 0 and frag_idx <= n);
    if (frag_idx == n) {
        return @min(@as(usize, strip_size), max_payload);
    }
    const offset = @as(u32, frag_idx) * max_payload;
    return @min(@as(usize, strip_size - offset), max_payload);
}

/// Encodes an original fragment (0..N-1) into `out_pkt` and returns the packet
/// length. Fails with error.Invalid for a null-equivalent input, a strip_id
/// outside 0..max_strips-1, a strip size outside the wire range, or a
/// frag_idx >= N, and with error.BufferTooSmall when `out_pkt` cannot hold the
/// packet.
pub fn encodeOriginal(
    strip_id: u8,
    frag_idx: u8,
    picture_num: u32,
    strip_data: []const u8,
    strip_size: u32,
    out_pkt: []u8,
) Status!usize {
    if (strip_id >= max_strips) return error.Invalid;
    const n = fragCount(strip_size);
    if (n == 0 or frag_idx >= n) return error.Invalid;
    if (strip_data.len < strip_size) return error.Invalid;
    const offset = @as(usize, frag_idx) * max_payload;
    const pay_len = payloadLen(strip_size, frag_idx);
    const total = header_size + pay_len;
    if (out_pkt.len < total) return error.BufferTooSmall;
    writeHeader(out_pkt, strip_id, frag_idx, picture_num, strip_size);
    @memcpy(out_pkt[header_size..total], strip_data[offset..][0..pay_len]);
    return total;
}

/// Encodes the parity fragment (index N) into `out_pkt` and returns the packet
/// length. Parity is the XOR of the originals aligned at 1390 bytes with
/// implicit zero padding, truncated to min(S, 1390) bytes (5.3). Fails with
/// the same statuses as encodeOriginal.
pub fn encodeParity(
    strip_id: u8,
    picture_num: u32,
    strip_data: []const u8,
    strip_size: u32,
    out_pkt: []u8,
) Status!usize {
    if (strip_id >= max_strips) return error.Invalid;
    const n = fragCount(strip_size);
    if (n == 0) return error.Invalid;
    if (strip_data.len < strip_size) return error.Invalid;
    const pay_len = @min(@as(usize, strip_size), max_payload);
    const total = header_size + pay_len;
    if (out_pkt.len < total) return error.BufferTooSmall;
    writeHeader(out_pkt, strip_id, n, picture_num, strip_size);
    const dst = out_pkt[header_size..total];
    @memset(dst, 0);
    var i: u8 = 0;
    while (i < n) : (i += 1) {
        const offset = @as(usize, i) * max_payload;
        const chunk = @min(@as(usize, strip_size - offset), pay_len);
        for (dst[0..chunk], strip_data[offset..][0..chunk]) |*d, src| d.* ^= src;
    }
    return total;
}

// ---------------------------------------------------------------------------
// Tests: ported from tests/unit/test_p1.c where the C test exercises the wire
// layer; the recovery half is in receiver.zig.

fn fillPattern(buf: []u8, seed: u8) void {
    for (buf, 0..) |*b, i| b.* = @truncate(i *% 37 +% @as(usize, seed) *% 13);
}

test "fragCount bounds and ceiling" {
    try std.testing.expectEqual(@as(u8, 0), fragCount(0));
    try std.testing.expectEqual(@as(u8, 0), fragCount(max_strip_size + 1));
    try std.testing.expectEqual(@as(u8, 255), fragCount(max_strip_size));
    try std.testing.expectEqual(@as(u8, 1), fragCount(1));
    try std.testing.expectEqual(@as(u8, 1), fragCount(1390));
    try std.testing.expectEqual(@as(u8, 2), fragCount(1391));
    try std.testing.expectEqual(@as(u8, 4), fragCount(4200));
}

test "header layout is the 12-byte big-endian P1 header" {
    var pkt: [max_packet]u8 = @splat(0xAA);
    writeHeader(&pkt, 3, 2, 0x0102_0304, 0x0000_056E);
    try std.testing.expectEqual(@as(u8, 'P'), pkt[0]);
    try std.testing.expectEqual(@as(u8, '1'), pkt[1]);
    try std.testing.expectEqual(@as(u8, 3), pkt[2]);
    try std.testing.expectEqual(@as(u8, 2), pkt[3]);
    try std.testing.expectEqualSlices(u8, &.{ 1, 2, 3, 4 }, pkt[4..8]);
    try std.testing.expectEqualSlices(u8, &.{ 0, 0, 0x05, 0x6E }, pkt[8..12]);
    const h = parseHeader(&pkt).?;
    try std.testing.expectEqual(@as(u8, 3), h.strip_id);
    try std.testing.expectEqual(@as(u8, 2), h.frag_idx);
    try std.testing.expectEqual(@as(u32, 0x0102_0304), h.picture_num);
    try std.testing.expectEqual(@as(u32, 0x056E), h.strip_size);
}

test "parseHeader rejects short packets and bad magic" {
    var pkt: [max_packet]u8 = @splat(0);
    writeHeader(&pkt, 0, 0, 1, 100);
    try std.testing.expect(parseHeader(pkt[0 .. header_size - 1]) == null);
    pkt[0] = 'X';
    try std.testing.expect(parseHeader(&pkt) == null);
    pkt[0] = 'P';
    pkt[1] = '2';
    try std.testing.expect(parseHeader(&pkt) == null);
    pkt[1] = '1';
    try std.testing.expect(parseHeader(&pkt) != null);
}

test "encodeOriginal rejects invalid arguments" {
    const strip = [_]u8{0x42};
    var pkt: [max_packet]u8 = undefined;
    try std.testing.expectError(error.Invalid, encodeOriginal(max_strips, 0, 0, &strip, 1, &pkt));
    try std.testing.expectError(error.Invalid, encodeOriginal(0, 0, 0, &strip, 0, &pkt));
    try std.testing.expectError(error.Invalid, encodeOriginal(0, 1, 0, &strip, 1, &pkt));
    try std.testing.expectError(error.Invalid, encodeOriginal(0, 0, 0, &strip, 2, &pkt));
    try std.testing.expectError(error.BufferTooSmall, encodeOriginal(0, 0, 0, &strip, 1, pkt[0..header_size]));
    try std.testing.expectEqual(header_size + 1, try encodeOriginal(0, 0, 0, &strip, 1, &pkt));
}

test "encodeParity rejects invalid arguments" {
    const strip = [_]u8{0x42};
    var pkt: [max_packet]u8 = undefined;
    try std.testing.expectError(error.Invalid, encodeParity(max_strips, 0, &strip, 1, &pkt));
    try std.testing.expectError(error.Invalid, encodeParity(0, 0, &strip, 0, &pkt));
    try std.testing.expectError(error.Invalid, encodeParity(0, 0, &strip, 2, &pkt));
    try std.testing.expectError(error.BufferTooSmall, encodeParity(0, 0, &strip, 1, pkt[0..header_size]));
    try std.testing.expectEqual(header_size + 1, try encodeParity(0, 0, &strip, 1, &pkt));
}

// Literal fixture: 3000-byte strip with 3 fragments; every byte of the first
// fragment is 0x11, of the second 0x22, of the third 0x33 (the third is 220
// bytes). Parity byte j is the XOR of the bytes at j in each fragment, with
// implicit zero padding past a fragment's end.
test "parity is the XOR of aligned fragments with zero padding" {
    var strip: [3000]u8 = undefined;
    @memset(strip[0..1390], 0x11);
    @memset(strip[1390..2780], 0x22);
    @memset(strip[2780..3000], 0x33);
    var pkt: [max_packet]u8 = undefined;
    const len = try encodeParity(1, 9, &strip, strip.len, &pkt);
    try std.testing.expectEqual(header_size + 1390, len);
    try std.testing.expectEqual(@as(u8, 3), pkt[3]); // parity index N
    try std.testing.expectEqual(@as(u8, 0x11 ^ 0x22 ^ 0x33), pkt[header_size]);
    try std.testing.expectEqual(@as(u8, 0x11 ^ 0x22), pkt[header_size + 1000]);
    try std.testing.expectEqual(@as(u8, 0x33), pkt[header_size + 1389]);
}

test "encodeOriginals round trip through the header" {
    var strip: [5560]u8 = undefined;
    fillPattern(&strip, 3);
    const n = fragCount(strip.len);
    try std.testing.expectEqual(@as(u8, 4), n);
    var pkt: [max_packet]u8 = undefined;
    var i: u8 = 0;
    while (i < n) : (i += 1) {
        const len = try encodeOriginal(2, i, 77, &strip, strip.len, &pkt);
        const h = parseHeader(pkt[0..len]).?;
        try std.testing.expectEqual(@as(u8, 2), h.strip_id);
        try std.testing.expectEqual(i, h.frag_idx);
        try std.testing.expectEqual(@as(u32, 77), h.picture_num);
        try std.testing.expectEqual(@as(u32, strip.len), h.strip_size);
        try std.testing.expectEqual(payloadLen(strip.len, i), len - header_size);
        try std.testing.expectEqualSlices(u8, strip[@as(usize, i) * max_payload ..][0 .. len - header_size], pkt[header_size..len]);
    }
}
