//! The only module that imports std.crypto primitives. Everything else uses
//! this wrapper so a primitive or policy change happens once.
//!
//! Uses Zig std.crypto (AES-GCM, ChaCha20-Poly1305, SHA-256, HMAC, HKDF,
//! X25519) instead of OpenSSL. Interoperability with the C implementation is
//! proven by tests/fixtures/noise.json and the independent Python verifier.

const std = @import("std");
const types = @import("types.zig");

pub const Status = types.Status;

/// AEAD algorithms used by Noise and P2.1 (C registry values preserved).
pub const AeadAlg = enum(u8) {
    aes_128_gcm = 0, // 16-byte key (P2.1 default)
    chacha20_poly1305 = 1, // 32-byte key (P2.1 and Noise ChaChaPoly)
    aes_256_gcm = 2, // 32-byte key (Noise AESGCM)
};

pub const tag_length = 16;
pub const nonce_length = 12;
pub const key_length_sha256 = 32;

pub const Sha256 = std.crypto.hash.sha2.Sha256;
pub const HmacSha256 = std.crypto.auth.hmac.sha2.HmacSha256;
pub const HkdfSha256 = std.crypto.kdf.hkdf.HkdfSha256;
pub const X25519 = std.crypto.dh.X25519;

/// Compile-time-checked zeroization that the optimizer may not elide.
pub fn zeroize(slice: anytype) void {
    const T = std.meta.Elem(@TypeOf(slice));
    std.crypto.secureZero(T, @constCast(slice));
}

/// Constant-time equality.
pub fn ctEq(a: []const u8, b: []const u8) bool {
    if (a.len != b.len) return false;
    var diff: [1]u8 = .{0};
    for (a, b) |x, y| diff[0] |= x ^ y;
    return std.crypto.timing_safe.eql([1]u8, diff, .{0});
}

pub fn aeadKeyLength(alg: AeadAlg) usize {
    return switch (alg) {
        .aes_128_gcm => 16,
        .chacha20_poly1305, .aes_256_gcm => 32,
    };
}

/// AEAD seal: writes ct.len bytes to ct and 16 bytes to tag.
pub fn aeadSeal(
    alg: AeadAlg,
    key: []const u8,
    nonce: *const [nonce_length]u8,
    aad: []const u8,
    pt: []const u8,
    ct: []u8,
    tag: *[tag_length]u8,
) Status!void {
    if (key.len != aeadKeyLength(alg) or ct.len != pt.len or
        pt.len + aad.len > std.math.maxInt(u32))
    {
        return error.Invalid;
    }
    switch (alg) {
        .aes_128_gcm => std.crypto.aead.aes_gcm.Aes128Gcm.encrypt(
            ct,
            tag,
            pt,
            aad,
            nonce.*,
            key[0..16].*,
        ),
        .chacha20_poly1305 => std.crypto.aead.chacha_poly.ChaCha20Poly1305.encrypt(
            ct,
            tag,
            pt,
            aad,
            nonce.*,
            key[0..32].*,
        ),
        .aes_256_gcm => std.crypto.aead.aes_gcm.Aes256Gcm.encrypt(
            ct,
            tag,
            pt,
            aad,
            nonce.*,
            key[0..32].*,
        ),
    }
}

/// AEAD open: verifies the tag. On failure pt is zeroized and P2_Auth is
/// returned without exposing partial plaintext.
pub fn aeadOpen(
    alg: AeadAlg,
    key: []const u8,
    nonce: *const [nonce_length]u8,
    aad: []const u8,
    ct: []const u8,
    tag: [tag_length]u8,
    pt: []u8,
) Status!void {
    if (key.len != aeadKeyLength(alg) or pt.len != ct.len or
        ct.len + aad.len > std.math.maxInt(u32))
    {
        return error.Invalid;
    }
    const result: std.crypto.errors.AuthenticationError!void = switch (alg) {
        .aes_128_gcm => std.crypto.aead.aes_gcm.Aes128Gcm.decrypt(
            pt,
            ct,
            tag,
            aad,
            nonce.*,
            key[0..16].*,
        ),
        .chacha20_poly1305 => std.crypto.aead.chacha_poly.ChaCha20Poly1305.decrypt(
            pt,
            ct,
            tag,
            aad,
            nonce.*,
            key[0..32].*,
        ),
        .aes_256_gcm => std.crypto.aead.aes_gcm.Aes256Gcm.decrypt(
            pt,
            ct,
            tag,
            aad,
            nonce.*,
            key[0..32].*,
        ),
    };
    result catch {
        zeroize(pt);
        return error.P2_Auth;
    };
}

pub fn sha256(data: []const u8) [32]u8 {
    var out: [32]u8 = undefined;
    Sha256.hash(data, &out, .{});
    return out;
}

pub fn hmacSha256(key: []const u8, data: []const u8) [32]u8 {
    var out: [32]u8 = undefined;
    HmacSha256.create(&out, data, key);
    return out;
}

/// RFC 5869 HKDF-Extract with SHA-256.
pub fn hkdfExtract(salt: []const u8, ikm: []const u8) [32]u8 {
    return HkdfSha256.extract(salt, ikm);
}

/// RFC 5869 HKDF-Expand with SHA-256.
pub fn hkdfExpand(prk: [32]u8, info: []const u8, okm: []u8) void {
    HkdfSha256.expand(okm, info, prk);
}

pub fn hkdf(salt: []const u8, ikm: []const u8, info: []const u8, okm: []u8) void {
    hkdfExpand(hkdfExtract(salt, ikm), info, okm);
}

pub fn x25519Public(priv_key: [32]u8) [32]u8 {
    return X25519.recoverPublicKey(priv_key);
}

pub const KeyPair = struct {
    secret: [32]u8,
    public: [32]u8,
};

pub fn x25519Dh(priv_key: [32]u8, peer_pub: [32]u8) Status![32]u8 {
    return X25519.scalarmult(priv_key, peer_pub) catch error.Crypto;
}

test "AEAD round trip and tamper rejection" {
    const key = @as([32]u8, @splat(7));
    const nonce = @as([12]u8, @splat(1));
    const pt = "prism aead test";
    var ct: [pt.len]u8 = undefined;
    var tag: [16]u8 = undefined;
    try aeadSeal(.chacha20_poly1305, &key, &nonce, "aad", pt, &ct, &tag);
    var back: [pt.len]u8 = undefined;
    try aeadOpen(.chacha20_poly1305, &key, &nonce, "aad", &ct, tag, &back);
    try std.testing.expectEqualSlices(u8, pt, &back);
    tag[0] ^= 1;
    try std.testing.expectError(error.P2_Auth, aeadOpen(.chacha20_poly1305, &key, &nonce, "aad", &ct, tag, &back));
    try std.testing.expectEqualSlices(u8, &@as([pt.len]u8, @splat(0)), &back);
}

test "SHA-256 known answer" {
    const digest = sha256("abc");
    const expected = [_]u8{
        0xba, 0x78, 0x16, 0xbf, 0x8f, 0x01, 0xcf, 0xea, 0x41, 0x41, 0x40, 0xde, 0x5d, 0xae, 0x22, 0x23,
        0xb0, 0x03, 0x61, 0xa3, 0x96, 0x17, 0x7a, 0x9c, 0xb4, 0x10, 0xff, 0x61, 0xf2, 0x00, 0x15, 0xad,
    };
    try std.testing.expectEqualSlices(u8, &expected, &digest);
}

test "HKDF-SHA-256 RFC 5869 test case 1" {
    const ikm = @as([22]u8, @splat(0x0b));
    const salt = [_]u8{ 0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c };
    const info = [_]u8{ 0xf0, 0xf1, 0xf2, 0xf3, 0xf4, 0xf5, 0xf6, 0xf7, 0xf8, 0xf9 };
    const expected = [_]u8{
        0x3c, 0xb2, 0x5f, 0x25, 0xfa, 0xac, 0xd5, 0x7a, 0x90, 0x43, 0x4f, 0x64, 0xd0, 0x36, 0x2f, 0x2a,
        0x2d, 0x2d, 0x0a, 0x90, 0xcf, 0x1a, 0x5a, 0x4c, 0x5d, 0xb0, 0x2d, 0x56, 0xec, 0xc4, 0xc5, 0xbf,
        0x34, 0x00, 0x72, 0x08, 0xd5, 0xb8, 0x87, 0x18, 0x58, 0x65,
    };
    var okm: [42]u8 = undefined;
    hkdf(&salt, &ikm, &info, &okm);
    try std.testing.expectEqualSlices(u8, &expected, &okm);
}

test "X25519 RFC 7748 vector" {
    const alice_priv = [_]u8{
        0x77, 0x07, 0x6d, 0x0a, 0x73, 0x18, 0xa5, 0x7d, 0x3c, 0x16, 0xc1, 0x72, 0x51, 0xb2, 0x66, 0x45,
        0xdf, 0x4c, 0x2f, 0x87, 0xeb, 0xc0, 0x99, 0x2a, 0xb1, 0x77, 0xfb, 0xa5, 0x1d, 0xb9, 0x2c, 0x2a,
    };
    const bob_pub = [_]u8{
        0xde, 0x9e, 0xdb, 0x7d, 0x7b, 0x7d, 0xc1, 0xb4, 0xd3, 0x5b, 0x61, 0xc2, 0xec, 0xe4, 0x35, 0x37,
        0x3f, 0x83, 0x43, 0xc8, 0x5b, 0x78, 0x67, 0x4d, 0xad, 0xfc, 0x7e, 0x14, 0x6f, 0x88, 0x2b, 0x4f,
    };
    const expected_shared = [_]u8{
        0x4a, 0x5d, 0x9d, 0x5b, 0xa4, 0xce, 0x2d, 0xe1, 0x72, 0x8e, 0x3b, 0xf4, 0x80, 0x35, 0x0f, 0x25,
        0xe0, 0x7e, 0x21, 0xc9, 0x47, 0xd1, 0x9e, 0x33, 0x76, 0xf0, 0x9b, 0x3c, 0x1e, 0x16, 0x17, 0x42,
    };
    const shared = try x25519Dh(alice_priv, bob_pub);
    try std.testing.expectEqualSlices(u8, &expected_shared, &shared);
}

test "ctEq" {
    try std.testing.expect(ctEq("abc", "abc"));
    try std.testing.expect(!ctEq("abc", "abd"));
    try std.testing.expect(!ctEq("abc", "ab"));
}
