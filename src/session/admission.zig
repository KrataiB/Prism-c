//! Responder admission (specification sections 8.5 and 8.6): stateless HMAC
//! cookies, a per-source and global token-bucket rate limiter, and the bounded
//! duplicate-handshake cache.
//!
//! One `Admission` value is shared by every responder session on the same
//! thread and must outlive them. It owns its cookie secrets and cache; time is
//! supplied by the caller as monotonic nanoseconds. No function performs I/O
//! or starts a thread.

const std = @import("std");
const crypto = @import("../crypto.zig");
const bytes = @import("../bytes.zig");
const types = @import("../types.zig");
const protocol = @import("../protocol.zig");

pub const Status = types.Status;
pub const PeerAddr = types.PeerAddr;

pub const cookie_bucket_sec: u64 = 60;
pub const cache_ttl_ns: u64 = 10 * std.time.ns_per_s;
pub const cache_max_total: usize = 256;
pub const cache_max_per_ip: usize = 4;
pub const init_timeout_ns: u64 = 8 * std.time.ns_per_s;
pub const confirm_timeout_ns: u64 = 1 * std.time.ns_per_s;
pub const idle_keepalive_ns: u64 = 1 * std.time.ns_per_s;
pub const silence_timeout_ns: u64 = 5 * std.time.ns_per_s;
pub const max_retransmits: u32 = 14;

const ns_per_sec: u64 = std.time.ns_per_s;

fn bucketOf(now_ns: u64) u32 {
    return @truncate((now_ns / ns_per_sec) / cookie_bucket_sec);
}

fn addrEq(a: *const PeerAddr, b: *const PeerAddr) bool {
    return a.ip_len == b.ip_len and a.port == b.port and
        std.mem.eql(u8, a.ip[0..a.ip_len], b.ip[0..b.ip_len]);
}

fn ipEq(a: *const PeerAddr, b: *const PeerAddr) bool {
    return a.ip_len == b.ip_len and std.mem.eql(u8, a.ip[0..a.ip_len], b.ip[0..b.ip_len]);
}

/// Stateless cookie context: a 32-byte secret rotated every 60-second bucket,
/// with the previous bucket's secret accepted for one more bucket.
pub const CookieCtx = struct {
    cur_secret: [32]u8 = @splat(0),
    prev_secret: [32]u8 = @splat(0),
    has_prev: bool = false,
    cur_bucket: u32 = 0,

    pub fn init(io: std.Io, now_ns: u64) CookieCtx {
        var ctx: CookieCtx = .{ .cur_bucket = bucketOf(now_ns) };
        io.random(ctx.cur_secret[0..]);
        return ctx;
    }

    pub fn rotateIfNeeded(self: *CookieCtx, io: std.Io, now_ns: u64) void {
        const b = bucketOf(now_ns);
        if (b == self.cur_bucket) return;
        if (b == self.cur_bucket +% 1) {
            self.prev_secret = self.cur_secret;
            self.has_prev = true;
        } else {
            crypto.zeroize(&self.prev_secret);
            self.has_prev = false;
        }
        self.cur_bucket = b;
        io.random(self.cur_secret[0..]);
    }

    fn computeWith(
        secret: [32]u8,
        addr: *const PeerAddr,
        e_prefix: [8]u8,
        bucket: u32,
    ) [protocol.hs_cookie_size]u8 {
        var port_be: [2]u8 = undefined;
        var bucket_be: [4]u8 = undefined;
        bytes.writeBe16(&port_be, addr.port);
        bytes.writeBe32(&bucket_be, bucket);
        var mac = crypto.HmacSha256.init(&secret);
        mac.update(addr.ip[0..addr.ip_len]);
        mac.update(&port_be);
        mac.update(&e_prefix);
        mac.update(&bucket_be);
        var full: [32]u8 = undefined;
        mac.final(&full);
        defer crypto.zeroize(&full);
        var cookie: [protocol.hs_cookie_size]u8 = undefined;
        @memcpy(&cookie, full[0..protocol.hs_cookie_size]);
        return cookie;
    }

    /// `Trunc16(HMAC-SHA-256(secret, src_ip || src_port || e[0:8] || bucket))`.
    pub fn compute(self: *CookieCtx, io: std.Io, addr: *const PeerAddr, e_prefix: [8]u8, now_ns: u64) [protocol.hs_cookie_size]u8 {
        self.rotateIfNeeded(io, now_ns);
        return computeWith(self.cur_secret, addr, e_prefix, self.cur_bucket);
    }

    /// Accepts a cookie from the current or, for one bucket, the previous secret.
    pub fn verify(self: *CookieCtx, io: std.Io, addr: *const PeerAddr, e_prefix: [8]u8, cookie: [protocol.hs_cookie_size]u8, now_ns: u64) bool {
        self.rotateIfNeeded(io, now_ns);
        const expect = computeWith(self.cur_secret, addr, e_prefix, self.cur_bucket);
        if (crypto.ctEq(&expect, &cookie)) return true;
        if (self.has_prev and self.cur_bucket > 0) {
            const prev = computeWith(self.prev_secret, addr, e_prefix, self.cur_bucket -% 1);
            if (crypto.ctEq(&prev, &cookie)) return true;
        }
        return false;
    }

    pub fn zeroize(self: *CookieCtx) void {
        crypto.zeroize(&self.cur_secret);
        crypto.zeroize(&self.prev_secret);
        self.has_prev = false;
    }
};

const RateBucket = struct {
    addr: PeerAddr = .{},
    tokens_milli: u64 = 0,
    last_ns: u64 = 0,
    used: bool = false,
};

/// Token bucket: `per_ip_per_sec` per source address and `global_per_sec`
/// overall, both in 1/1000-token units.
pub const RateLimiter = struct {
    per_ip_per_sec: u32 = 0,
    global_per_sec: u32 = 0,
    global_tokens_milli: u64 = 0,
    global_last_ns: u64 = 0,
    buckets: [64]RateBucket = @splat(.{}),

    pub fn init(per_ip_per_sec: u32, global_per_sec: u32) RateLimiter {
        return .{
            .per_ip_per_sec = per_ip_per_sec,
            .global_per_sec = global_per_sec,
            .global_tokens_milli = @as(u64, global_per_sec) * 1000,
        };
    }

    pub fn allow(self: *RateLimiter, addr: *const PeerAddr, now_ns: u64) bool {
        refill(&self.global_tokens_milli, &self.global_last_ns, self.global_per_sec, now_ns);
        if (self.global_tokens_milli < 1000) return false;

        var slot: usize = 64;
        var oldest: usize = 0;
        for (0..64) |i| {
            if (self.buckets[i].used and ipEq(&self.buckets[i].addr, addr)) {
                slot = i;
                break;
            }
            if (!self.buckets[i].used and slot == 64) slot = i;
            if (self.buckets[i].last_ns < self.buckets[oldest].last_ns) oldest = i;
        }
        if (slot == 64) slot = oldest;
        const b = &self.buckets[slot];
        if (!b.used or !ipEq(&b.addr, addr)) {
            b.used = true;
            b.addr = addr.*;
            b.addr.port = 0;
            b.tokens_milli = @as(u64, self.per_ip_per_sec) * 1000;
            b.last_ns = now_ns;
        } else {
            refill(&b.tokens_milli, &b.last_ns, self.per_ip_per_sec, now_ns);
        }
        if (b.tokens_milli < 1000) return false;
        b.tokens_milli -= 1000;
        self.global_tokens_milli -= 1000;
        return true;
    }
};

fn refill(tokens_milli: *u64, last_ns: *u64, rate_per_sec: u32, now_ns: u64) void {
    const cap: u64 = @as(u64, rate_per_sec) * 1000;
    if (last_ns.* == 0) {
        tokens_milli.* = cap;
        last_ns.* = now_ns;
        return;
    }
    if (now_ns > last_ns.*) {
        const dt_ns = now_ns - last_ns.*;
        const add: u64 = @intCast((@as(u128, dt_ns) * rate_per_sec * 1000) / ns_per_sec);
        if (add > 0) {
            if (add >= cap or tokens_milli.* > cap - add) {
                tokens_milli.* = cap;
            } else {
                tokens_milli.* += add;
            }
            last_ns.* = now_ns;
        }
    }
}

const CacheEntry = struct {
    used: bool = false,
    addr: PeerAddr = .{},
    e_pub: [32]u8 = @splat(0),
    resp_pkt: [protocol.hs_max_udp_payload]u8 = undefined,
    resp_len: usize = 0,
    created_ns: u64 = 0,
    owner_id: u64 = 0,
};

/// Bounded cache of responder handshake responses keyed by
/// (source address, source port, client ephemeral key).
pub const HandshakeCache = struct {
    entries: [cache_max_total]CacheEntry = @splat(.{}),
    max_per_ip: usize = cache_max_per_ip,
    ttl_ns: u64 = cache_ttl_ns,

    pub fn init(ttl_ns: u64, max_per_ip: usize) HandshakeCache {
        return .{
            .ttl_ns = if (ttl_ns == 0) cache_ttl_ns else ttl_ns,
            .max_per_ip = if (max_per_ip == 0) cache_max_per_ip else max_per_ip,
        };
    }

    pub fn find(self: *const HandshakeCache, addr: *const PeerAddr, e_pub: [32]u8, now_ns: u64) ?*const CacheEntry {
        for (&self.entries) |*e| {
            if (e.used and now_ns >= e.created_ns and now_ns - e.created_ns <= self.ttl_ns and
                addrEq(&e.addr, addr) and std.mem.eql(u8, &e.e_pub, &e_pub))
            {
                return e;
            }
        }
        return null;
    }

    /// Copies a cached response into `out_pkt`.
    pub fn lookup(
        self: *const HandshakeCache,
        addr: *const PeerAddr,
        e_pub: [32]u8,
        now_ns: u64,
        out_pkt: []u8,
    ) ?usize {
        const e = self.find(addr, e_pub, now_ns) orelse return null;
        if (out_pkt.len < e.resp_len) return null;
        @memcpy(out_pkt[0..e.resp_len], e.resp_pkt[0..e.resp_len]);
        return e.resp_len;
    }

    pub fn remove(self: *HandshakeCache, owner_id: u64) void {
        for (&self.entries) |*e| {
            if (e.used and e.owner_id == owner_id) e.used = false;
        }
    }

    /// Inserts a response. A new ephemeral from the same address replaces the
    /// old entry; per-IP and total bounds evict the oldest entries.
    pub fn put(
        self: *HandshakeCache,
        addr: *const PeerAddr,
        e_pub: [32]u8,
        resp_pkt: []const u8,
        now_ns: u64,
    ) ?*CacheEntry {
        if (resp_pkt.len > protocol.hs_max_udp_payload) return null;

        var free_idx: usize = cache_max_total;
        var oldest_idx: usize = 0;
        var ip_count: usize = 0;
        var ip_oldest: usize = cache_max_total;
        for (&self.entries, 0..) |*e, i| {
            if (e.used and now_ns > e.created_ns and now_ns - e.created_ns > self.ttl_ns) {
                e.used = false;
            }
            if (!e.used) {
                if (free_idx == cache_max_total) free_idx = i;
                continue;
            }
            if (addrEq(&e.addr, addr)) {
                free_idx = i;
                break;
            }
            if (ipEq(&e.addr, addr)) {
                ip_count += 1;
                if (ip_oldest == cache_max_total or e.created_ns < self.entries[ip_oldest].created_ns) {
                    ip_oldest = i;
                }
            }
            if (e.created_ns < self.entries[oldest_idx].created_ns) oldest_idx = i;
        }

        var target = free_idx;
        if (ip_count >= self.max_per_ip and ip_oldest < cache_max_total) {
            target = ip_oldest;
        } else if (target == cache_max_total) {
            target = oldest_idx;
        }

        const dst = &self.entries[target];
        dst.used = true;
        dst.addr = addr.*;
        dst.e_pub = e_pub;
        @memcpy(dst.resp_pkt[0..resp_pkt.len], resp_pkt);
        dst.resp_len = resp_pkt.len;
        dst.created_ns = now_ns;
        dst.owner_id = 0;
        return dst;
    }
};

/// One admission context shared by responder sessions on a thread: cookie
/// secrets, rate limiter, duplicate cache and owner-id counter.
pub const Admission = struct {
    cookie: CookieCtx,
    rate: RateLimiter,
    cache: HandshakeCache,
    next_owner_id: u64 = 0,

    /// Creates admission with defaults: 10 requests/s per IP, 1000 total,
    /// 256 cached responses (4 per IP, 10 s TTL).
    pub fn create(io: std.Io, now_ns: u64) Admission {
        return .{
            .cookie = CookieCtx.init(io, now_ns),
            .rate = RateLimiter.init(10, 1000),
            .cache = HandshakeCache.init(cache_ttl_ns, cache_max_per_ip),
        };
    }

    /// Erases cookie secrets. Call before releasing the value.
    pub fn destroy(self: *Admission) void {
        self.cookie.zeroize();
        crypto.zeroize(std.mem.asBytes(&self.rate));
        crypto.zeroize(std.mem.asBytes(&self.cache));
    }
};

test "cookie accepts current bucket, tolerates one rotation, expires after two" {
    const t0: u64 = 1000 * std.time.ns_per_s;
    var threaded: std.Io.Threaded = .init(std.testing.allocator, .{});
    defer threaded.deinit();
    const io = threaded.io();
    var cc = CookieCtx.init(io, t0);
    const addr: PeerAddr = .{ .ip = .{ 127, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0 }, .ip_len = 4, .port = 5290 };
    const ep = [8]u8{ 1, 2, 3, 4, 5, 6, 7, 8 };
    const cookie = cc.compute(io, &addr, ep, t0);
    try std.testing.expect(cc.verify(io, &addr, ep, cookie, t0));
    // Wrong source port is rejected.
    var addr2 = addr;
    addr2.port = 5291;
    try std.testing.expect(!cc.verify(io, &addr2, ep, cookie, t0));
    // Next 60 s bucket: accepted through the previous secret.
    try std.testing.expect(cc.verify(io, &addr, ep, cookie, t0 + 60 * std.time.ns_per_s));
    // Two buckets later: rejected.
    try std.testing.expect(!cc.verify(io, &addr, ep, cookie, t0 + 120 * std.time.ns_per_s));
    cc.zeroize();
}

test "cookie binds the ephemeral prefix and the address family" {
    const t0: u64 = 1234;
    var threaded: std.Io.Threaded = .init(std.testing.allocator, .{});
    defer threaded.deinit();
    const io = threaded.io();
    var cc = CookieCtx.init(io, t0);
    const v4: PeerAddr = .{ .ip = .{ 10, 1, 2, 3, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0 }, .ip_len = 4, .port = 7 };
    const v6: PeerAddr = .{ .ip = .{ 10, 1, 2, 3, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0 }, .ip_len = 16, .port = 7 };
    const ep = [8]u8{ 9, 8, 7, 6, 5, 4, 3, 2 };
    const cookie = cc.compute(io, &v4, ep, t0);
    try std.testing.expect(!cc.verify(io, &v6, ep, cookie, t0));
    var other_ep = ep;
    other_ep[0] ^= 1;
    try std.testing.expect(!cc.verify(io, &v4, other_ep, cookie, t0));
}

test "rate limiter per-IP and refill" {
    const t0: u64 = 5_000_000_000;
    var rl = RateLimiter.init(2, 10);
    const addr: PeerAddr = .{ .ip = .{ 127, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0 }, .ip_len = 4, .port = 5290 };
    try std.testing.expect(rl.allow(&addr, t0));
    try std.testing.expect(rl.allow(&addr, t0));
    try std.testing.expect(!rl.allow(&addr, t0));
    try std.testing.expect(rl.allow(&addr, t0 + std.time.ns_per_s));
}

test "rate limiter global cap" {
    var rl = RateLimiter.init(100, 2);
    const a: PeerAddr = .{ .ip = .{ 1, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0 }, .ip_len = 4, .port = 1 };
    const b: PeerAddr = .{ .ip = .{ 2, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0 }, .ip_len = 4, .port = 1 };
    const c: PeerAddr = .{ .ip = .{ 3, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0 }, .ip_len = 4, .port = 1 };
    try std.testing.expect(rl.allow(&a, 1));
    try std.testing.expect(rl.allow(&b, 1));
    try std.testing.expect(!rl.allow(&c, 1));
}

test "handshake cache hit, TTL expiry and ownership" {
    const t0: u64 = 1_000_000_000;
    var cache = HandshakeCache.init(cache_ttl_ns, 4);
    const addr: PeerAddr = .{ .ip = .{ 10, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0 }, .ip_len = 4, .port = 4000 };
    var e32: [32]u8 = @splat(0);
    e32[0] = 9;
    const fake_resp = "CACHED-RESPONSE";
    var out: [64]u8 = undefined;
    const entry = cache.put(&addr, e32, fake_resp, t0).?;
    entry.owner_id = 7;
    const got = cache.lookup(&addr, e32, t0 + 5 * std.time.ns_per_s, &out).?;
    try std.testing.expectEqual(fake_resp.len, got);
    try std.testing.expectEqualStrings(fake_resp, out[0..got]);
    try std.testing.expect(cache.lookup(&addr, e32, t0 + 11 * std.time.ns_per_s, &out) == null);
    cache.remove(7);
}

test "handshake cache is bounded per IP and overall" {
    const t0: u64 = 100;
    var cache = HandshakeCache.init(cache_ttl_ns, 2);
    var resp = [_]u8{0xAA};
    // Distinct ports under one IP exercise the per-IP bound.
    for (0..3) |i| {
        var addr: PeerAddr = .{ .ip = .{ 10, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0 }, .ip_len = 4, .port = @intCast(4000 + i) };
        var e: [32]u8 = @splat(0);
        e[0] = @intCast(i);
        resp[0] = @intCast(i);
        _ = cache.put(&addr, e, &resp, t0 + i).?;
    }
    var live: usize = 0;
    for (&cache.entries) |*e| {
        if (e.used) live += 1;
    }
    try std.testing.expectEqual(@as(usize, 2), live);

    // The newest entry survives; the oldest was evicted.
    var newest_e: [32]u8 = @splat(0);
    newest_e[0] = 2;
    const newest_addr: PeerAddr = .{ .ip = .{ 10, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0 }, .ip_len = 4, .port = 4002 };
    var out: [8]u8 = undefined;
    try std.testing.expectEqual(@as(usize, 1), cache.lookup(&newest_addr, newest_e, t0 + 5, &out).?);
    try std.testing.expectEqual(@as(u8, 2), out[0]);
    const oldest_addr: PeerAddr = .{ .ip = .{ 10, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0 }, .ip_len = 4, .port = 4000 };
    var oldest_e: [32]u8 = @splat(0);
    oldest_e[0] = 0;
    try std.testing.expect(cache.lookup(&oldest_addr, oldest_e, t0 + 5, &out) == null);

    // A new ephemeral from the same address replaces the entry, not grows it.
    var e: [32]u8 = @splat(0);
    e[0] = 9;
    _ = cache.put(&newest_addr, e, &resp, t0 + 10).?;
    live = 0;
    for (&cache.entries) |*x| {
        if (x.used) live += 1;
    }
    try std.testing.expectEqual(@as(usize, 2), live);
}

test "admission defaults and null-free destroy" {
    var threaded: std.Io.Threaded = .init(std.testing.allocator, .{});
    defer threaded.deinit();
    var admission = Admission.create(threaded.io(), 42);
    defer admission.destroy();
    try std.testing.expectEqual(@as(u32, 10), admission.rate.per_ip_per_sec);
    try std.testing.expectEqual(@as(u32, 1000), admission.rate.global_per_sec);
    try std.testing.expectEqual(cache_max_per_ip, admission.cache.max_per_ip);
    try std.testing.expectEqual(@as(u64, 0), admission.next_owner_id);
}
