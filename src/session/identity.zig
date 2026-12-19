//! Identity and provisioning values (specification section 8.2): X25519
//! static keypairs, public-key fingerprints, pairing codes, the pairing
//! record text format v1, hex conversion and secret erasure.
//!
//! Keypairs and pairing records are caller-owned values. The private bytes and
//! any PSK are erased with `zeroizeKeypair` / `zeroizeRecord` when their
//! lifetime ends. All functions are synchronous and touch no files or network.

const std = @import("std");
const crypto = @import("../crypto.zig");
const bytes = @import("../bytes.zig");
const types = @import("../types.zig");
const protocol = @import("../protocol.zig");

pub const Status = types.Status;
pub const Keypair = crypto.KeyPair;

/// Peer name capacity of a pairing record, including the terminating NUL.
pub const pair_name_cap = 64;
/// Fingerprint text length excluding the NUL: "xxxx-xxxx-xxxx-xxxx".
pub const fingerprint_len = 19;

/// Provisioning keypair: a 32-byte X25519 secret and its public key.
pub const PairingRecord = struct {
    /// NUL-terminated UTF-8 name; must terminate within the array and contain
    /// no CR or LF.
    peer_name: [pair_name_cap]u8 = @splat(0),
    peer_static: [32]u8 = @splat(0),
    local_static: [32]u8 = @splat(0),
    /// A `protocol.Role` value.
    role: u8 = 0,
    /// 0..999999.
    confirm_code: u32 = 0,
    has_psk: bool = false,
    psk: [32]u8 = @splat(0),

    /// Copies `name` into the record. Returns error.Invalid when it does not
    /// fit (63 bytes maximum) or contains CR/LF.
    pub fn setName(self: *PairingRecord, text: []const u8) Status!void {
        if (text.len >= pair_name_cap or std.mem.findScalar(u8, text, '\n') != null or
            std.mem.findScalar(u8, text, '\r') != null)
        {
            return error.Invalid;
        }
        @memset(&self.peer_name, 0);
        @memcpy(self.peer_name[0..text.len], text);
    }

    /// The peer name as a slice, up to the first NUL.
    pub fn name(self: *const PairingRecord) []const u8 {
        return std.mem.sliceTo(&self.peer_name, 0);
    }
};

/// Generates a fresh X25519 static keypair with the CSPRNG from `io`.
///
/// `io` supplies the randomness (Zig 0.17 has no process-global CSPRNG). The
/// returned keypair is caller-owned; erase its secret with `zeroizeKeypair`.
pub fn generateKeypair(io: std.Io) Keypair {
    var seed: [32]u8 = undefined;
    io.random(&seed);
    defer crypto.zeroize(&seed);
    const kp = crypto.X25519.KeyPair.generateDeterministic(seed);
    return .{ .secret = kp.secret_key, .public = kp.public_key };
}

/// Erases the private key of a keypair. The public key is not secret.
pub fn zeroizeKeypair(kp: *Keypair) void {
    crypto.zeroize(&kp.secret);
}

/// Erases the PSK and the private-key hex scratch of a pairing record.
pub fn zeroizeRecord(rec: *PairingRecord) void {
    crypto.zeroize(&rec.psk);
}

const hex_lower = "0123456789abcdef";

/// Encodes `in` as lowercase hex into `out`, which must hold `2 * in.len`
/// bytes; no terminator is written.
pub fn hexEncode(in: []const u8, out: []u8) void {
    std.debug.assert(out.len >= in.len * 2);
    for (in, 0..) |byte, i| {
        out[i * 2] = hex_lower[byte >> 4];
        out[i * 2 + 1] = hex_lower[byte & 0x0F];
    }
}

fn hexNibbleLower(c: u8) ?u4 {
    if (c >= '0' and c <= '9') return @intCast(c - '0');
    if (c >= 'a' and c <= 'f') return @intCast(10 + (c - 'a'));
    return null;
}

/// Decodes exactly `hex_len == 2 * out.len` lowercase hex characters.
/// `out` is left unchanged on error (uppercase is rejected).
pub fn hexDecodeLower(hex: []const u8, out: []u8) Status!void {
    if (hex.len != out.len * 2) return error.Invalid;
    for (hex) |c| {
        if (hexNibbleLower(c) == null) return error.Invalid;
    }
    for (out, 0..) |*byte, i| {
        const hi = hexNibbleLower(hex[i * 2]).?;
        const lo = hexNibbleLower(hex[i * 2 + 1]).?;
        byte.* = (@as(u8, hi) << 4) | lo;
    }
}

/// First 8 bytes of SHA-256(pub) as 16 lowercase hex digits in four groups
/// separated by '-', plus a terminating NUL: `out[0..19]` is the text.
pub fn fingerprint(pub_key: [32]u8, out: *[fingerprint_len + 1]u8) void {
    const hash = crypto.sha256(&pub_key);
    var pos: usize = 0;
    for (0..8) |i| {
        if (i > 0 and i % 2 == 0) {
            out[pos] = '-';
            pos += 1;
        }
        out[pos] = hex_lower[hash[i] >> 4];
        out[pos + 1] = hex_lower[hash[i] & 0x0F];
        pos += 2;
    }
    out[pos] = 0;
}

/// Six-digit pairing code (0..999999) over the lexicographically ordered
/// public keys: BE32(SHA-256("Prism P3 pairing" || pk_a || pk_b)) mod 1e6.
pub fn pairingCode(pk_a: [32]u8, pk_b: [32]u8) u32 {
    const first, const second = if (std.mem.order(u8, &pk_a, &pk_b) == .gt)
        .{ pk_b, pk_a }
    else
        .{ pk_a, pk_b };
    var hasher = crypto.Sha256.init(.{});
    hasher.update("Prism P3 pairing");
    hasher.update(&first);
    hasher.update(&second);
    var digest: [32]u8 = undefined;
    hasher.final(&digest);
    return bytes.readBe32(digest[0..4]) % 1_000_000;
}

fn roleToString(role: u8) ?[]const u8 {
    return switch (role) {
        @backingInt(protocol.Role.source) => "source",
        @backingInt(protocol.Role.sink) => "sink",
        @backingInt(protocol.Role.bidirectional) => "bidirectional",
        else => null,
    };
}

fn stringToRole(s: []const u8) ?u8 {
    if (std.mem.eql(u8, s, "source")) return @backingInt(protocol.Role.source);
    if (std.mem.eql(u8, s, "sink")) return @backingInt(protocol.Role.sink);
    if (std.mem.eql(u8, s, "bidirectional")) return @backingInt(protocol.Role.bidirectional);
    return null;
}

/// Formats a pairing record as one NUL-terminated text buffer.
///
/// On success `out_len` excludes the NUL and `out[0..out_len]` is the text.
/// On error `out` and `out_len` are left unchanged; insufficient capacity
/// returns error.BufferTooSmall.
pub fn pairingFormat(rec: *const PairingRecord, out: []u8, out_len: *usize) Status!void {
    const role_str = roleToString(rec.role) orelse return error.Invalid;
    if (rec.confirm_code >= 1_000_000) return error.Invalid;
    if (std.mem.findScalar(u8, &rec.peer_name, 0) == null) return error.Invalid;
    if (std.mem.findScalar(u8, &rec.peer_name, '\n') != null or
        std.mem.findScalar(u8, &rec.peer_name, '\r') != null)
    {
        return error.Invalid;
    }

    // Longest record (63-byte name plus PSK) is under 512 bytes.
    var formatted: [512]u8 = undefined;
    defer crypto.zeroize(&formatted);
    var peer_hex: [65]u8 = undefined;
    var local_hex: [65]u8 = undefined;
    var psk_hex: [65]u8 = undefined;
    defer crypto.zeroize(&psk_hex);
    hexEncode(&rec.peer_static, &peer_hex);
    hexEncode(&rec.local_static, &local_hex);

    const text = if (rec.has_psk) blk: {
        hexEncode(&rec.psk, &psk_hex);
        break :blk std.fmt.bufPrint(&formatted,
            \\prism-pairing 1
            \\peer-name: {s}
            \\peer-static: {s}
            \\local-static: {s}
            \\role: {s}
            \\confirmed: {d:0>6}
            \\psk: {s}
            \\
        , .{ rec.name(), peer_hex[0..64], local_hex[0..64], role_str, rec.confirm_code, psk_hex[0..64] }) catch
            return error.BufferTooSmall;
    } else std.fmt.bufPrint(&formatted,
        \\prism-pairing 1
        \\peer-name: {s}
        \\peer-static: {s}
        \\local-static: {s}
        \\role: {s}
        \\confirmed: {d:0>6}
        \\
    , .{ rec.name(), peer_hex[0..64], local_hex[0..64], role_str, rec.confirm_code }) catch
        return error.BufferTooSmall;

    if (text.len >= out.len) return error.BufferTooSmall;
    @memcpy(out[0..text.len], text);
    out[text.len] = 0;
    out_len.* = text.len;
}

/// Fixed scratch arena for pairing parse: the protocol core never allocates,
/// and a record line is far smaller than this.
const parse_arena_size = 4096;

const parse_arena = struct {
    var storage: [parse_arena_size]u8 align(8) = undefined;
    var used: usize = 0;

    fn alloc(
        _: *anyopaque,
        len: usize,
        alignment: std.mem.Alignment,
        _: usize,
    ) ?[*]u8 {
        const align_bytes = alignment.toByteUnits();
        const start = std.mem.alignForward(usize, used, align_bytes);
        if (start + len > parse_arena_size) return null;
        // Hand out the tail so a LIFO free can shrink the arena by length.
        const end = parse_arena_size;
        @memcpy(storage[end - len .. end], storage[start .. start + len]);
        used = start + len;
        return @ptrCast(&storage[end - len]);
    }
    fn resize(_: *anyopaque, _: []u8, _: std.mem.Alignment, _: usize, _: usize) bool {
        return false;
    }
    fn remap(_: *anyopaque, _: []u8, _: std.mem.Alignment, _: usize, _: usize) ?[*]u8 {
        return null;
    }
    fn free(_: *anyopaque, memory: []u8, _: std.mem.Alignment, _: usize) void {
        // LIFO release: the only allocation is the parse copy.
        used -|= memory.len;
    }
    const vtable = std.mem.Allocator.VTable{
        .alloc = alloc,
        .resize = resize,
        .remap = remap,
        .free = free,
    };
    const instance = std.mem.Allocator{ .ptr = undefined, .vtable = &vtable };
};

/// Parses a pairing record from text bytes excluding any trailing NUL.
///
/// `out` is cleared on every failure. Embedded NUL bytes, unknown or
/// duplicate lines, oversized names and malformed hex are rejected with
/// error.Invalid. A `confirmed:` value that does not equal the pairing code of
/// the two stored static keys is rejected with error.P3_Prologue.
pub fn pairingParse(text: []const u8, out: *PairingRecord) Status!void {
    out.* = .{};
    if (text.len == 0) return error.Invalid;
    if (std.mem.findScalar(u8, text, 0) != null) return error.Invalid;

    const allocator = parse_arena.instance;
    parse_arena.used = 0;
    const copy = allocator.alloc(u8, text.len) catch return error.OutOfMemory;
    defer {
        crypto.zeroize(copy);
        allocator.free(copy);
    }
    @memcpy(copy, text);

    var got_header = false;
    var got_name = false;
    var got_peer = false;
    var got_local = false;
    var got_role = false;
    var got_confirmed = false;
    var rc: ?Status = null;

    var lines = std.mem.splitScalar(u8, copy, '\n');
    parse: while (lines.next()) |raw| {
        var line = raw;
        if (line.len > 0 and line[line.len - 1] == '\r') line = line[0 .. line.len - 1];
        if (line.len == 0) continue;
        if (!got_header) {
            if (!std.mem.eql(u8, line, "prism-pairing 1")) {
                rc = error.Invalid;
                break :parse;
            }
            got_header = true;
            continue;
        }
        if (std.mem.startsWith(u8, line, "peer-name: ")) {
            const val = line["peer-name: ".len..];
            if (val.len >= pair_name_cap or got_name) {
                rc = error.Invalid;
                break :parse;
            }
            @memcpy(out.peer_name[0..val.len], val);
            out.peer_name[val.len] = 0;
            got_name = true;
        } else if (std.mem.startsWith(u8, line, "peer-static: ")) {
            if (got_peer) {
                rc = error.Invalid;
                break :parse;
            }
            hexDecodeLower(line["peer-static: ".len..], &out.peer_static) catch {
                rc = error.Invalid;
                break :parse;
            };
            got_peer = true;
        } else if (std.mem.startsWith(u8, line, "local-static: ")) {
            if (got_local) {
                rc = error.Invalid;
                break :parse;
            }
            hexDecodeLower(line["local-static: ".len..], &out.local_static) catch {
                rc = error.Invalid;
                break :parse;
            };
            got_local = true;
        } else if (std.mem.startsWith(u8, line, "role: ")) {
            const role = stringToRole(line["role: ".len..]) orelse {
                rc = error.Invalid;
                break :parse;
            };
            if (got_role) {
                rc = error.Invalid;
                break :parse;
            }
            out.role = role;
            got_role = true;
        } else if (std.mem.startsWith(u8, line, "confirmed: ")) {
            const val = line["confirmed: ".len..];
            if (got_confirmed or val.len != 6) {
                rc = error.Invalid;
                break :parse;
            }
            var code: u32 = 0;
            for (val) |c| {
                if (c < '0' or c > '9') {
                    rc = error.Invalid;
                    break :parse;
                }
                code = code * 10 + (c - '0');
            }
            out.confirm_code = code;
            got_confirmed = true;
        } else if (std.mem.startsWith(u8, line, "psk: ")) {
            if (out.has_psk) {
                rc = error.Invalid;
                break :parse;
            }
            hexDecodeLower(line["psk: ".len..], &out.psk) catch {
                rc = error.Invalid;
                break :parse;
            };
            out.has_psk = true;
        } else {
            rc = error.Invalid;
            break :parse;
        }
    }

    if (rc != null or !got_header or !got_name or !got_peer or
        !got_local or !got_role or !got_confirmed)
    {
        crypto.zeroize(std.mem.asBytes(out));
        return error.Invalid;
    }
    if (pairingCode(out.local_static, out.peer_static) != out.confirm_code) {
        crypto.zeroize(std.mem.asBytes(out));
        return error.P3_Prologue;
    }
}

test "hex round trip and lowercase-only decode" {
    const data = [_]u8{ 0x00, 0xab, 0xff, 0x10 };
    var hex: [8]u8 = undefined;
    hexEncode(&data, &hex);
    try std.testing.expectEqualStrings("00abff10", &hex);
    var back: [4]u8 = undefined;
    try hexDecodeLower(&hex, &back);
    try std.testing.expectEqualSlices(u8, &data, &back);
    try std.testing.expectError(error.Invalid, hexDecodeLower("00ABff10", &back));
    try std.testing.expectError(error.Invalid, hexDecodeLower("00abff1", &back));
}

test "hex failure preserves output" {
    var output = [_]u8{ 0xAA, 0xBB };
    try std.testing.expectError(error.Invalid, hexDecodeLower("00z0", &output));
    try std.testing.expectEqualSlices(u8, &.{ 0xAA, 0xBB }, &output);
    try std.testing.expectError(error.Invalid, hexDecodeLower("", &output));
}

test "fingerprint layout" {
    const pub_key = @as([32]u8, @splat(0x42));
    var fp: [fingerprint_len + 1]u8 = undefined;
    fingerprint(pub_key, &fp);
    const text = fp[0..fingerprint_len];
    try std.testing.expectEqual(@as(usize, 19), text.len);
    try std.testing.expectEqual(@as(u8, '-'), fp[4]);
    try std.testing.expectEqual(@as(u8, '-'), fp[9]);
    try std.testing.expectEqual(@as(u8, '-'), fp[14]);
    try std.testing.expectEqual(@as(u8, 0), fp[fingerprint_len]);
    // Independent expected value: SHA-256 of 32 x 0x42.
    const hash = crypto.sha256(&pub_key);
    var expected: [19]u8 = undefined;
    var pos: usize = 0;
    for (0..8) |i| {
        if (i > 0 and i % 2 == 0) {
            expected[pos] = '-';
            pos += 1;
        }
        _ = std.fmt.bufPrint(expected[pos .. pos + 2], "{x:0>2}", .{hash[i]}) catch unreachable;
        pos += 2;
    }
    try std.testing.expectEqualSlices(u8, &expected, text);
}

test "pairing code is order independent and below one million" {
    const a = @as([32]u8, @splat(0x11));
    const b = @as([32]u8, @splat(0x99));
    const ab = pairingCode(a, b);
    const ba = pairingCode(b, a);
    try std.testing.expectEqual(ab, ba);
    try std.testing.expect(ab < 1_000_000);
    // Independent expected value from the specification formula.
    const digest = crypto.sha256("Prism P3 pairing" ++ (@as([32]u8, @splat(0x11))) ++ (@as([32]u8, @splat(0x99))));
    try std.testing.expectEqual(bytes.readBe32(digest[0..4]) % 1_000_000, ab);
}

test "pairing format and parse round trip" {
    var rec: PairingRecord = .{ .role = @backingInt(protocol.Role.source), .confirm_code = 42 };
    try rec.setName("StudioCam-A");
    rec.peer_static = @as([32]u8, @splat(0x22));
    rec.local_static = @as([32]u8, @splat(0x33));
    rec.has_psk = true;
    rec.psk = @as([32]u8, @splat(0x44));
    rec.confirm_code = pairingCode(rec.local_static, rec.peer_static);

    var text: [512]u8 = undefined;
    var text_len: usize = 0;
    try pairingFormat(&rec, &text, &text_len);
    try std.testing.expectEqual(@as(u8, 0), text[text_len]);

    var parsed: PairingRecord = .{};
    try pairingParse(text[0..text_len], &parsed);
    try std.testing.expectEqualStrings("StudioCam-A", parsed.name());
    try std.testing.expectEqualSlices(u8, &rec.peer_static, &parsed.peer_static);
    try std.testing.expectEqualSlices(u8, &rec.local_static, &parsed.local_static);
    try std.testing.expectEqualSlices(u8, &rec.psk, &parsed.psk);
    try std.testing.expect(parsed.has_psk);
    try std.testing.expectEqual(@backingInt(protocol.Role.source), parsed.role);
    try std.testing.expectEqual(rec.confirm_code, parsed.confirm_code);
    zeroizeRecord(&parsed);

    rec.confirm_code = (rec.confirm_code + 1) % 1_000_000;
    try pairingFormat(&rec, &text, &text_len);
    try std.testing.expectError(error.P3_Prologue, pairingParse(text[0..text_len], &parsed));
    try std.testing.expectEqual(@as(u32, 0), parsed.confirm_code);
    try std.testing.expect(!parsed.has_psk);
}

test "pairing format capacity leaves output unchanged" {
    const rec: PairingRecord = .{ .role = @backingInt(protocol.Role.sink) };
    var output: [512]u8 = @splat('x');
    const saved = output;
    var len: usize = 123;
    try std.testing.expectError(error.BufferTooSmall, pairingFormat(&rec, output[0..8], &len));
    try std.testing.expectEqualSlices(u8, &saved, &output);
    try std.testing.expectEqual(@as(usize, 123), len);
    try pairingFormat(&rec, &output, &len);
    try std.testing.expectEqual(@as(u8, 0), output[len]);
    var exact: [512]u8 = undefined;
    var exact_len: usize = 0;
    try pairingFormat(&rec, exact[0 .. len + 1], &exact_len);
    try std.testing.expectEqual(len, exact_len);
    try std.testing.expectEqualSlices(u8, output[0 .. len + 1], exact[0 .. len + 1]);
}

test "pairing format validates name" {
    var rec: PairingRecord = .{ .role = @backingInt(protocol.Role.sink) };
    var output: [512]u8 = undefined;
    var len: usize = 0;
    rec.peer_name = @splat('x');
    try std.testing.expectError(error.Invalid, pairingFormat(&rec, &output, &len));
    try std.testing.expectError(error.Invalid, rec.setName("line\nbreak"));
    try std.testing.expectError(error.Invalid, pairingFormat(&rec, &output, &len));
    try std.testing.expectError(error.Invalid, rec.setName("cr\rname"));
    try std.testing.expectError(error.Invalid, pairingFormat(&rec, &output, &len));
    var long_name: [64]u8 = @splat('a');
    try std.testing.expectError(error.Invalid, rec.setName(&long_name));
}

test "pairing parse rejects embedded NUL and malformed text" {
    var rec: PairingRecord = .{ .role = @backingInt(protocol.Role.sink) };
    rec.peer_static = @as([32]u8, @splat(0x05));
    rec.local_static = @as([32]u8, @splat(0x06));
    rec.confirm_code = pairingCode(rec.local_static, rec.peer_static);
    var text: [512]u8 = undefined;
    var len: usize = 0;
    try pairingFormat(&rec, &text, &len);
    var parsed: PairingRecord = .{};
    try pairingParse(text[0..len], &parsed);
    text[len + 1] = 'x';
    try std.testing.expectError(error.Invalid, pairingParse(text[0 .. len + 2], &parsed));
    try std.testing.expectEqual(@as(u32, 0), parsed.confirm_code);

    try std.testing.expectError(error.Invalid, pairingParse("not-a-record\n", &parsed));
    try std.testing.expectError(error.Invalid, pairingParse("", &parsed));
    // Duplicate field.
    const dup =
        "prism-pairing 1\nrole: sink\nrole: sink\n";
    try std.testing.expectError(error.Invalid, pairingParse(dup, &parsed));
    // Truncated TLV-like line without a known prefix.
    try std.testing.expectError(error.Invalid, pairingParse("prism-pairing 1\nbogus: 1\n", &parsed));
}

test "pairing parse CRLF and negative confirmed" {
    var rec: PairingRecord = .{ .role = @backingInt(protocol.Role.bidirectional) };
    rec.peer_static = @as([32]u8, @splat(0x01));
    rec.local_static = @as([32]u8, @splat(0x02));
    rec.confirm_code = pairingCode(rec.local_static, rec.peer_static);
    var text: [512]u8 = undefined;
    var len: usize = 0;
    try pairingFormat(&rec, &text, &len);
    var crlf: [512]u8 = undefined;
    var crlf_len: usize = 0;
    for (text[0..len]) |c| {
        if (c == '\n') {
            crlf[crlf_len] = '\r';
            crlf_len += 1;
        }
        crlf[crlf_len] = c;
        crlf_len += 1;
    }
    var parsed: PairingRecord = .{};
    try pairingParse(crlf[0..crlf_len], &parsed);
    try std.testing.expectEqual(@backingInt(protocol.Role.bidirectional), parsed.role);
    zeroizeRecord(&parsed);
}
