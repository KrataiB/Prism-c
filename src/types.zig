//! Shared value types: status/error registry, peer address, modular frame
//! comparison (specification sections 3.4 and 10.1).

const std = @import("std");

/// Status and error code registry (spec 10.1, 13.8).
///
/// P2_OK_OLD, P2_OK_DUP and P2_OK_STALE have wire semantic 0 but are
/// distinct outcomes for the receiver, so they keep distinct tags.
pub const Status = error{
    P2_Old,
    P2_Dup,
    P2_Stale,
    P2_Session,
    P2_Auth,
    P3_Version,
    P3_Prologue,
    P3_UnknownKey,
    P3_Negotiation,
    P3_Cookie,
    P3_Timeout,
    P3_Rate,
    Invalid,
    BufferTooSmall,
    Crypto,
    Io,
    OutOfMemory,
    State,
    Unsupported,
};

/// Numeric wire value for a status, matching the C registry.
pub fn statusValue(err: Status) i32 {
    return switch (err) {
        error.P2_Old, error.P2_Dup, error.P2_Stale => 0,
        error.P2_Session => -1,
        error.P2_Auth => -2,
        error.P3_Version => -20,
        error.P3_Prologue => -21,
        error.P3_UnknownKey => -22,
        error.P3_Negotiation => -23,
        error.P3_Cookie => -24,
        error.P3_Timeout => -25,
        error.P3_Rate => -26,
        error.Invalid => -100,
        error.BufferTooSmall => -101,
        error.Crypto => -102,
        error.Io => -103,
        error.OutOfMemory => -104,
        error.State => -105,
        error.Unsupported => -106,
    };
}

/// Binary IPv4/IPv6 address; ip_len is 4 or 16 and port is host order.
pub const PeerAddr = struct {
    ip: [16]u8 = @splat(0),
    ip_len: u8 = 0,
    port: u16 = 0,

    pub fn ipSlice(self: *const PeerAddr) []const u8 {
        return self.ip[0..self.ip_len];
    }
};

/// Specification 3.4 modular comparison: positive when a is newer than b.
pub inline fn frameDiff(a: u32, b: u32) i32 {
    return @bitCast(a -% b);
}

test "frameDiff wraps like signed 32-bit subtraction" {
    try std.testing.expectEqual(@as(i32, 1), frameDiff(1, 0));
    try std.testing.expectEqual(@as(i32, 1), frameDiff(0, 0xFFFF_FFFF));
    try std.testing.expectEqual(@as(i32, -1), frameDiff(0xFFFF_FFFF, 0));
    try std.testing.expectEqual(@as(i32, 0), frameDiff(7, 7));
}

test "statusValue matches the wire registry" {
    try std.testing.expectEqual(@as(i32, 0), statusValue(error.P2_Old));
    try std.testing.expectEqual(@as(i32, -2), statusValue(error.P2_Auth));
    try std.testing.expectEqual(@as(i32, -24), statusValue(error.P3_Cookie));
    try std.testing.expectEqual(@as(i32, -106), statusValue(error.Unsupported));
}
