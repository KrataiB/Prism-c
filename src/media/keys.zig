//! P2.1 epoch key schedule (specification 7.7, 8.8, 8.10).
//!
//! The schedule keeps one HKDF pseudo-random key, the current epoch key and
//! the previous epoch key for a bounded grace window. Rotation advances the
//! epoch label modulo 16 while a generation counter keeps derivations
//! distinct across label wraps. A context is single-thread owned.
//!
//! Ownership: `init` fills a caller-owned context; `zeroizeAll` ends the
//! secret lifetime. No key bytes are returned through public accessors
//! except the explicit `deriveEpoch`/`lookupKey` helpers used by the wire
//! layer.

const std = @import("std");
const types = @import("../types.zig");
const protocol = @import("../protocol.zig");
const bytes = @import("../bytes.zig");
const crypto = @import("../crypto.zig");

const Status = types.Status;

pub const epoch_max_ns: u64 = std.time.ns_per_hour; // 1 hour
pub const epoch_max_pkts: u64 = 1 << 30; // 2^30 packets
pub const default_grace_ns: u64 = 10 * std.time.ns_per_s;
pub const session_max_ns: u64 = 24 * std.time.ns_per_hour;
pub const session_max_pkts: u64 = 1 << 31;

/// Mutable media key schedule. Fields mirror the C `prism_media_context`
/// because the wire and receiver layers read the counters directly.
pub const MediaContext = struct {
    alg: crypto.AeadAlg = .aes_128_gcm,
    key_len: usize = 0, // 0 marks a closed/zeroized schedule
    session_id: u32 = 0,
    prk: [32]u8 = @splat(0),
    current_epoch: u8 = 0, // 0..15
    epoch_gen: u32 = 0, // increments on every rotation
    epoch_wraps: u32 = 0, // increments when the epoch wraps to 0
    cur_key: [32]u8 = @splat(0),
    session_start_ns: u64 = 0,
    epoch_start_ns: u64 = 0,
    epoch_pkt_count: u64 = 0,
    session_pkt_count: u64 = 0,
    grace_ns: u64 = 0,
    has_prev_epoch: bool = false,
    prev_epoch: u8 = 0,
    prev_key: [32]u8 = @splat(0),
    grace_deadline_ns: u64 = 0,
    rehandshake_required: bool = false,
    use_dir_keys: bool = false, // per-direction keys (8.8); both peers must agree
};

/// Public snapshot of the schedule state (p2.h `prism_media_info_t`).
pub const Info = struct {
    session_id: u32 = 0,
    key_epoch: u8 = 0,
    rehandshake_required: bool = false,
};

/// Snapshot of the schedule for status reporting. A zeroized schedule is a
/// closed context and reports State.
pub fn getInfo(media: *const MediaContext) Status!Info {
    if (media.key_len == 0) return error.State;
    return .{
        .session_id = media.session_id,
        .key_epoch = media.current_epoch,
        .rehandshake_required = media.rehandshake_required,
    };
}

/// Derive the key for an epoch label and generation: `HKDF-Expand(prk,
/// "P2-epoch" || epoch || session_id [|| gen], key_len)` (7.7, 8.8). The
/// generation is appended only when nonzero so the first epoch matches the
/// spec's three-field info exactly.
pub fn deriveEpoch(ks: *const MediaContext, epoch: u8, gen: u32, out_key: *[32]u8) Status!void {
    var info: [8 + 1 + 4 + 4]u8 = undefined;
    @memcpy(info[0..8], "P2-epoch");
    info[8] = epoch & 0x0F;
    bytes.writeBe32(info[9..13], ks.session_id);
    var info_len: usize = 13;
    if (gen > 0) {
        bytes.writeBe32(info[13..17], gen);
        info_len = 17;
    }
    out_key.* = @splat(0);
    crypto.hkdfExpand(ks.prk, info[0..info_len], out_key[0..ks.key_len]);
}

/// Derive a per-direction key from an epoch key: `HKDF-Expand(HKDF-Extract(
/// "", epoch_key), "P2-dir" || dir, key_len)` (8.8).
pub fn getDirKey(ks: *const MediaContext, epoch_key: [32]u8, dir: u8, out_key: *[32]u8) Status!void {
    var prk = crypto.hkdfExtract(&.{}, epoch_key[0..ks.key_len]);
    defer crypto.zeroize(&prk);
    const info = [7]u8{ 'P', '2', '-', 'd', 'i', 'r', dir & 1 };
    out_key.* = @splat(0);
    crypto.hkdfExpand(prk, &info, out_key[0..ks.key_len]);
}

/// Look up the key for an epoch accepted at `now_ns`: the current epoch, or
/// the previous epoch inside its grace window. Any other epoch fails with
/// P2_Auth before AEAD (7.7).
pub fn lookup(ks: *const MediaContext, epoch: u8, dir: u8, now_ns: u64, out_key: *[32]u8) Status!void {
    const base: [32]u8 = blk: {
        if (epoch == ks.current_epoch) break :blk ks.cur_key;
        if (ks.has_prev_epoch and epoch == ks.prev_epoch and now_ns <= ks.grace_deadline_ns) {
            break :blk ks.prev_key;
        }
        return error.P2_Auth;
    };
    return lookupKey(ks, base, dir, out_key);
}

/// Key actually used for AEAD: the per-direction key when enabled, else the
/// epoch key truncated to key_len.
pub fn lookupKey(ks: *const MediaContext, base: [32]u8, dir: u8, out_key: *[32]u8) Status!void {
    if (ks.use_dir_keys) return getDirKey(ks, base, dir, out_key);
    out_key.* = @splat(0);
    @memcpy(out_key[0..ks.key_len], base[0..ks.key_len]);
}

/// Initialize the schedule from the P3-derived master and media salt (8.8).
/// AES-256-GCM is rejected: P2.1 uses AES-128-GCM or ChaCha20-Poly1305.
/// A zero session id becomes 1 and a zero grace period becomes the 10 s
/// default.
pub fn init(
    ks: *MediaContext,
    master: *const [32]u8,
    media_salt: *const [32]u8,
    session_id: u32,
    alg: crypto.AeadAlg,
    grace_ns: u64,
    now_ns: u64,
) Status!void {
    const klen = crypto.aeadKeyLength(alg);
    if (klen == 0 or alg == .aes_256_gcm) return error.Invalid;
    ks.* = .{};
    ks.alg = alg;
    ks.key_len = klen;
    ks.session_id = if (session_id == 0) 1 else session_id;
    ks.current_epoch = 0;
    ks.epoch_gen = 0;
    ks.epoch_wraps = 0;
    ks.session_start_ns = now_ns;
    ks.epoch_start_ns = now_ns;
    ks.grace_ns = if (grace_ns == 0) default_grace_ns else grace_ns;

    ks.prk = crypto.hkdfExtract(media_salt, master);
    deriveEpoch(ks, 0, 0, &ks.cur_key) catch |err| {
        zeroizeAll(ks);
        return err;
    };
}

/// Rotate to the next epoch: demote the current key to the grace window and
/// derive the next generation. Two epoch wraps, or 24 hours, force a
/// rehandshake (8.10).
pub fn rotate(ks: *MediaContext, now_ns: u64) Status!void {
    const next_epoch: u8 = (ks.current_epoch + 1) & 0x0F;
    const next_gen: u32 = ks.epoch_gen + 1;
    var next_key: [32]u8 = @splat(0);
    deriveEpoch(ks, next_epoch, next_gen, &next_key) catch |err| {
        crypto.zeroize(&next_key);
        return err;
    };
    ks.prev_key = ks.cur_key;
    ks.prev_epoch = ks.current_epoch;
    ks.has_prev_epoch = true;
    ks.grace_deadline_ns = now_ns + ks.grace_ns;

    ks.cur_key = next_key;
    crypto.zeroize(&next_key);
    ks.current_epoch = next_epoch;
    ks.epoch_gen = next_gen;
    ks.epoch_start_ns = now_ns;
    ks.epoch_pkt_count = 0;

    if (next_epoch == 0) {
        ks.epoch_wraps += 1;
        if (ks.epoch_wraps >= 2) ks.rehandshake_required = true;
    }
    if (now_ns >= ks.session_start_ns and now_ns - ks.session_start_ns >= session_max_ns) {
        ks.rehandshake_required = true;
    }
}

/// Rotation triggers (7.7): one hour, 2^30 packets, or a frame id close to
/// its 32-bit wrap.
pub fn needsRotation(ks: *const MediaContext, now_ns: u64, current_frame_id: u32) bool {
    if (now_ns >= ks.epoch_start_ns and now_ns - ks.epoch_start_ns >= epoch_max_ns) return true;
    if (ks.epoch_pkt_count >= epoch_max_pkts) return true;
    if (current_frame_id >= 0xFFFF_F000) return true;
    return false;
}

/// Wipe all secret material and mark the context closed (key_len = 0).
pub fn zeroizeAll(ks: *MediaContext) void {
    crypto.zeroize(&ks.prk);
    crypto.zeroize(&ks.cur_key);
    crypto.zeroize(&ks.prev_key);
    ks.has_prev_epoch = false;
    ks.key_len = 0;
    ks.current_epoch = 0;
    ks.prev_epoch = 0;
}

// ---------------------------------------------------------------------------
// Tests

const testing = std.testing;

fn testMaster() [32]u8 {
    var master: [32]u8 = undefined;
    for (0..32) |i| master[i] = @intCast(i + 1);
    return master;
}

fn testSalt() [32]u8 {
    var salt: [32]u8 = undefined;
    for (0..32) |i| salt[i] = @intCast(0xA0 + i);
    return salt;
}

test "init rejects invalid algorithms and defaults zero ids" {
    var ks: MediaContext = undefined;
    const master = testMaster();
    const salt = testSalt();
    try testing.expectError(error.Invalid, init(&ks, &master, &salt, 3, .aes_256_gcm, 0, 0));

    try init(&ks, &master, &salt, 0, .aes_128_gcm, 0, 100);
    defer zeroizeAll(&ks);
    try testing.expectEqual(@as(u32, 1), ks.session_id);
    try testing.expectEqual(@as(usize, 16), ks.key_len);
    try testing.expectEqual(default_grace_ns, ks.grace_ns);
    try testing.expectEqual(@as(u8, 0), ks.current_epoch);
    try testing.expectEqual(@as(u32, 0), ks.epoch_gen);
}

test "epoch derivation is deterministic and generation-separated" {
    var ks: MediaContext = undefined;
    const master = testMaster();
    const salt = testSalt();
    try init(&ks, &master, &salt, 42, .chacha20_poly1305, 0, 0);
    defer zeroizeAll(&ks);

    var a: [32]u8 = undefined;
    var b: [32]u8 = undefined;
    var c: [32]u8 = undefined;
    try deriveEpoch(&ks, 5, 0, &a);
    try deriveEpoch(&ks, 5, 0, &b);
    try testing.expectEqualSlices(u8, a[0..32], b[0..32]);
    try deriveEpoch(&ks, 5, 1, &c);
    try testing.expect(!std.mem.eql(u8, a[0..32], c[0..32]));
    // Bytes beyond key_len are always zeroed.
    var aes: MediaContext = undefined;
    try init(&aes, &master, &salt, 42, .aes_128_gcm, 0, 0);
    defer zeroizeAll(&aes);
    var half: [32]u8 = undefined;
    try deriveEpoch(&aes, 1, 0, &half);
    try testing.expectEqualSlices(u8, &@as([16]u8, @splat(0)), half[16..32]);
}

test "direction keys differ per direction and from the epoch key" {
    var ks: MediaContext = undefined;
    const master = testMaster();
    const salt = testSalt();
    try init(&ks, &master, &salt, 7, .aes_128_gcm, 0, 0);
    defer zeroizeAll(&ks);
    var k0: [32]u8 = undefined;
    var k1: [32]u8 = undefined;
    try getDirKey(&ks, ks.cur_key, 0, &k0);
    try getDirKey(&ks, ks.cur_key, 1, &k1);
    try testing.expect(!std.mem.eql(u8, k0[0..16], k1[0..16]));
    try testing.expect(!std.mem.eql(u8, k0[0..16], ks.cur_key[0..16]));
}

test "grace window accepts the previous epoch only until its deadline" {
    var ks: MediaContext = undefined;
    const master = testMaster();
    const salt = testSalt();
    try init(&ks, &master, &salt, 9, .aes_128_gcm, 5 * std.time.ns_per_s, 0);
    defer zeroizeAll(&ks);
    try rotate(&ks, 100);
    try testing.expectEqual(@as(u8, 1), ks.current_epoch);
    try testing.expect(ks.has_prev_epoch);
    try testing.expectEqual(@as(u8, 0), ks.prev_epoch);

    var k: [32]u8 = undefined;
    try lookup(&ks, 0, 0, 100 + 5 * std.time.ns_per_s, &k); // at the deadline
    try testing.expectError(error.P2_Auth, lookup(&ks, 0, 0, 101 + 5 * std.time.ns_per_s, &k));
    try testing.expectError(error.P2_Auth, lookup(&ks, 7, 0, 0, &k));
}

test "rotation triggers on time, packet budget and frame wrap" {
    var ks: MediaContext = undefined;
    const master = testMaster();
    const salt = testSalt();
    try init(&ks, &master, &salt, 1, .aes_128_gcm, 0, 1000);
    defer zeroizeAll(&ks);
    try testing.expect(!needsRotation(&ks, 1000, 0));
    try testing.expect(needsRotation(&ks, 1000 + epoch_max_ns, 0));
    ks.epoch_pkt_count = epoch_max_pkts;
    try testing.expect(needsRotation(&ks, 1000, 0));
    ks.epoch_pkt_count = 0;
    try testing.expect(needsRotation(&ks, 1000, 0xFFFF_F000));
    try testing.expect(!needsRotation(&ks, 1000, 0xFFFF_EFFF));
}

test "second epoch wrap and session lifetime require a rehandshake" {
    var ks: MediaContext = undefined;
    const master = testMaster();
    const salt = testSalt();
    try init(&ks, &master, &salt, 1, .aes_128_gcm, 0, 0);
    defer zeroizeAll(&ks);
    var i: u32 = 0;
    while (i < 16) : (i += 1) try rotate(&ks, 0);
    try testing.expectEqual(@as(u32, 1), ks.epoch_wraps);
    try testing.expect(!ks.rehandshake_required);
    while (i < 32) : (i += 1) try rotate(&ks, 0);
    try testing.expectEqual(@as(u32, 2), ks.epoch_wraps);
    try testing.expect(ks.rehandshake_required);

    var ks2: MediaContext = undefined;
    try init(&ks2, &master, &salt, 1, .aes_128_gcm, 0, 0);
    defer zeroizeAll(&ks2);
    try rotate(&ks2, session_max_ns);
    try testing.expect(ks2.rehandshake_required);
}

test "info reports closed contexts as State" {
    var ks: MediaContext = undefined;
    const master = testMaster();
    const salt = testSalt();
    try init(&ks, &master, &salt, 0x55, .aes_128_gcm, 0, 0);
    const info = try getInfo(&ks);
    try testing.expectEqual(@as(u32, 0x55), info.session_id);
    try testing.expectEqual(@as(u8, 0), info.key_epoch);
    zeroizeAll(&ks);
    try testing.expectError(error.State, getInfo(&ks));
}
