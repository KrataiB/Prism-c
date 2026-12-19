//! Pairing records on top of the identity module: the text format of
//! specification section 8.2 and its six-digit confirmation code.
//!
//! A pairing record is a caller-owned value. Its PSK is erased with
//! `zeroizeRecord` when its lifetime ends. Parsing never allocates on the heap:
//! the protocol core keeps a fixed scratch arena so it stays freestanding.

const std = @import("std");
const identity = @import("identity.zig");
const protocol = @import("../protocol.zig");
const types = @import("../types.zig");

pub const Status = types.Status;
pub const PairingRecord = identity.PairingRecord;
pub const pair_name_cap = identity.pair_name_cap;

/// Six-digit confirmation code shown by both devices during pairing.
pub fn pairingCode(pk_a: [32]u8, pk_b: [32]u8) u32 {
    return identity.pairingCode(pk_a, pk_b);
}

/// Formats a record as NUL-terminated text (see `identity.pairingFormat`).
pub fn format(rec: *const PairingRecord, out: []u8, out_len: *usize) Status!void {
    return identity.pairingFormat(rec, out, out_len);
}

/// Parses text bytes excluding a trailing NUL (see `identity.pairingParse`).
pub fn parse(text: []const u8, out: *PairingRecord) Status!void {
    return identity.pairingParse(text, out);
}

/// Erases the PSK of a parsed or formatted record.
pub fn zeroizeRecord(rec: *PairingRecord) void {
    identity.zeroizeRecord(rec);
}

test "pairing module delegates the record format" {
    var rec: PairingRecord = .{ .role = @backingInt(protocol.Role.sink) };
    try rec.setName("receiver");
    rec.peer_static = @as([32]u8, @splat(0x11));
    rec.local_static = @as([32]u8, @splat(0x22));
    rec.confirm_code = pairingCode(rec.local_static, rec.peer_static);
    var text: [512]u8 = undefined;
    var len: usize = 0;
    try format(&rec, &text, &len);
    var parsed: PairingRecord = .{};
    try parse(text[0..len], &parsed);
    try std.testing.expectEqualStrings("receiver", parsed.name());
    try std.testing.expectEqual(rec.confirm_code, parsed.confirm_code);
    zeroizeRecord(&parsed);
}
