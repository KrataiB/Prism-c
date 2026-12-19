//! Byte-order helpers. All multi-byte wire integers are big-endian unless a
//! field says otherwise (specification 3.4).

const std = @import("std");

pub inline fn readBe16(p: *const [2]u8) u16 {
    return std.mem.readInt(u16, p, .big);
}

pub inline fn readBe32(p: *const [4]u8) u32 {
    return std.mem.readInt(u32, p, .big);
}

pub inline fn readBe64(p: *const [8]u8) u64 {
    return std.mem.readInt(u64, p, .big);
}

pub inline fn writeBe16(p: *[2]u8, v: u16) void {
    std.mem.writeInt(u16, p, v, .big);
}

pub inline fn writeBe32(p: *[4]u8, v: u32) void {
    std.mem.writeInt(u32, p, v, .big);
}

pub inline fn writeBe64(p: *[8]u8, v: u64) void {
    std.mem.writeInt(u64, p, v, .big);
}

/// The Noise nonce for ChaCha20-Poly1305 is a little-endian counter.
pub inline fn writeLe64(p: *[8]u8, v: u64) void {
    std.mem.writeInt(u64, p, v, .little);
}

test "big-endian round trip" {
    var buf: [8]u8 = undefined;
    writeBe32(buf[0..4], 0x0102_0304);
    try std.testing.expectEqualSlices(u8, &.{ 1, 2, 3, 4 }, buf[0..4]);
    try std.testing.expectEqual(@as(u32, 0x0102_0304), readBe32(buf[0..4]));
    writeBe16(buf[0..2], 0xABCD);
    try std.testing.expectEqual(@as(u16, 0xABCD), readBe16(buf[0..2]));
    writeBe64(buf[0..8], 0x0102_0304_0506_0708);
    try std.testing.expectEqual(@as(u64, 0x0102_0304_0506_0708), readBe64(buf[0..8]));
}

test "little-endian nonce counter" {
    var buf: [8]u8 = undefined;
    writeLe64(&buf, 1);
    try std.testing.expectEqualSlices(u8, &.{ 1, 0, 0, 0, 0, 0, 0, 0 }, &buf);
}
