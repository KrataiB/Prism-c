//! Integer nanosecond token-bucket pacer (specification 9.3).
//!
//! Credit accrues in bits at `rate_bps`, with the sub-second part kept exactly
//! in `rem_num` (always below `ns_per_sec`), so no rounding is lost between
//! calls. A caller-owned monotonic clock and sleep callback drive the pacer; it
//! never reads a wall clock and never sleeps on its own.
//!
//! Ported from `src/pacing/pacer.c` and `include/prism/pacer.h`; the C test
//! file `tests/unit/test_pacer.c` is the behavioral oracle.

const std = @import("std");

pub const ns_per_sec: u64 = 1_000_000_000;

/// Sentinel returned by `Pacer.pace` for invalid input, arithmetic overflow,
/// a backwards clock, or a sleep callback that returned early.
pub const pace_failure: u64 = std.math.maxInt(u64);

/// Monotonic clock, in nanoseconds, borrowed into the pacer.
pub const NowFn = *const fn (user: ?*anyopaque) u64;

/// Sleep callback, borrowed into the pacer. It must handle interrupted waits
/// and may not return before the requested interval has elapsed.
pub const SleepFn = *const fn (user: ?*anyopaque, ns: u64) void;

/// Failure reasons behind a `pace_failure` result.
pub const PaceError = error{
    /// A field is out of range or a callback is missing.
    Invalid,
    /// The 128-bit credit or delay arithmetic exceeded the representable range.
    Overflow,
    /// The clock moved backwards.
    ClockBackwards,
    /// The sleep callback returned before the requested interval elapsed.
    IncompleteSleep,
};

/// Token-bucket pacer state.
///
/// Single-thread owned. The callbacks and `user` pointer are borrowed and must
/// stay valid for the lifetime of the value; the pacer does not free them.
pub const Pacer = struct {
    rate_bps: u64 = 0,
    /// Maximum accumulated credit, in bits.
    burst_bits: u64 = 0,
    /// Whole bits currently available.
    tokens_bits: u64 = 0,
    /// Exact fractional remainder in [0, ns_per_sec).
    rem_num: u64 = 0,
    last_ns: u64 = 0,
    initialized: bool = false,
    now_fn: NowFn,
    sleep_fn: SleepFn,
    user: ?*anyopaque,

    fn validSelf(self: *const Pacer) bool {
        return self.rate_bps != 0 and
            self.tokens_bits <= self.burst_bits and
            self.rem_num < ns_per_sec;
    }

    /// Accrues credit for the elapsed interval. The first call only anchors
    /// the clock.
    fn refill(self: *Pacer, now: u64) bool {
        if (!self.initialized) {
            self.initialized = true;
            self.last_ns = now;
            return true;
        }
        if (now < self.last_ns) return false;
        const credit: u128 = @as(u128, now - self.last_ns) * self.rate_bps + self.rem_num;
        const room: u128 = @as(u128, self.burst_bits - self.tokens_bits) * ns_per_sec;
        if (credit >= room) {
            self.tokens_bits = self.burst_bits;
            self.rem_num = 0;
        } else {
            self.tokens_bits += @intCast(credit / ns_per_sec);
            self.rem_num = @intCast(credit % ns_per_sec);
        }
        self.last_ns = now;
        return true;
    }

    /// Creates a pacer with a full burst of credit.
    ///
    /// `rate_mbps` must be positive, `burst_bytes * 8` must fit in a u64, and
    /// both callbacks are required. On failure nothing is written to `out`.
    pub fn init(
        out: *Pacer,
        rate_mbps: u32,
        burst_bytes: usize,
        now_fn: NowFn,
        sleep_fn: SleepFn,
        user: ?*anyopaque,
    ) error{Invalid}!void {
        if (rate_mbps == 0 or burst_bytes > std.math.maxInt(u64) / 8) return error.Invalid;
        const burst_bits: u64 = @as(u64, @intCast(burst_bytes)) * 8;
        out.* = .{
            .rate_bps = @as(u64, rate_mbps) * 1_000_000,
            .burst_bits = burst_bits,
            .tokens_bits = burst_bits,
            .now_fn = now_fn,
            .sleep_fn = sleep_fn,
            .user = user,
        };
    }

    /// Changes the rate. Elapsed credit is accrued at the old rate first; on
    /// failure the pacer is unchanged.
    pub fn setRateMbps(self: *Pacer, rate_mbps: u32) error{ Invalid, ClockBackwards }!void {
        if (!self.validSelf() or rate_mbps == 0) return error.Invalid;
        var next = self.*;
        if (!next.refill(next.now_fn(next.user))) return error.ClockBackwards;
        next.rate_bps = @as(u64, rate_mbps) * 1_000_000;
        self.* = next;
    }

    /// Acquires credit for `pkt_bytes`, sleeping at most once.
    ///
    /// Returns the nanoseconds actually slept (at least the requested
    /// interval) on success, or `pace_failure` on error. On error the pacer
    /// state is unchanged, though the callback may already have slept.
    /// Fractional credit is retained.
    pub fn pace(self: *Pacer, pkt_bytes: usize) u64 {
        return self.paceDetailed(pkt_bytes) catch pace_failure;
    }

    /// Like `pace`, but reports why pacing failed.
    pub fn paceDetailed(self: *Pacer, pkt_bytes: usize) PaceError!u64 {
        if (!self.validSelf() or pkt_bytes > std.math.maxInt(u64) / 8) return error.Invalid;
        var next = self.*;
        const now = next.now_fn(next.user);
        if (!next.refill(now)) return error.ClockBackwards;
        const need_bits: u64 = @as(u64, @intCast(pkt_bytes)) * 8;
        if (next.tokens_bits >= need_bits) {
            next.tokens_bits -= need_bits;
            self.* = next;
            return 0;
        }

        const deficit = need_bits - next.tokens_bits;
        const missing: u128 = @as(u128, deficit) * ns_per_sec - next.rem_num;
        const delay: u128 = (missing + next.rate_bps - 1) / next.rate_bps;
        if (delay >= pace_failure or delay > pace_failure - now) return error.Overflow;
        const wait: u64 = @intCast(delay);
        next.sleep_fn(next.user, wait);
        const after = next.now_fn(next.user);
        if (after < now) return error.ClockBackwards;
        if (after - now < wait) return error.IncompleteSleep;

        var credit: u128 = @as(u128, after - now) * next.rate_bps + next.rem_num;
        credit -= @as(u128, deficit) * ns_per_sec;
        if (credit >= @as(u128, next.burst_bits) * ns_per_sec) {
            next.tokens_bits = next.burst_bits;
            next.rem_num = 0;
        } else {
            next.tokens_bits = @intCast(credit / ns_per_sec);
            next.rem_num = @intCast(credit % ns_per_sec);
        }
        next.last_ns = after;
        self.* = next;
        return after - now;
    }
};

/// Fake clock for tests: `slept` accumulates requested sleep scaled by
/// `factor`, so a factor above one models an oversleeping callback.
const FakeClock = struct {
    now: u64 = 0,
    slept: u64 = 0,
    factor: u64,
    calls: u32 = 0,
    rewind_after_sleep: bool = false,
    rewind_to: u64 = 0,

    fn now_fn(user: ?*anyopaque) u64 {
        const clock: *FakeClock = @ptrCast(@alignCast(user.?));
        clock.calls += 1;
        // A clock that moved backwards after the second reading (the one
        // taken after the sleep).
        if (clock.rewind_after_sleep and clock.calls >= 2) return clock.rewind_to;
        return clock.now;
    }

    fn sleep_fn(user: ?*anyopaque, ns: u64) void {
        const clock: *FakeClock = @ptrCast(@alignCast(user.?));
        clock.slept += ns * clock.factor;
        clock.now += ns * clock.factor;
    }
};

fn newTestPacer(clock: *FakeClock, rate_mbps: u32, burst_bytes: usize) !Pacer {
    var pacer: Pacer = undefined;
    try Pacer.init(&pacer, rate_mbps, burst_bytes, FakeClock.now_fn, FakeClock.sleep_fn, clock);
    return pacer;
}

test "configuration validation" {
    var clock = FakeClock{ .factor = 1 };
    var pacer: Pacer = undefined;
    try std.testing.expectError(error.Invalid, Pacer.init(&pacer, 0, 1, FakeClock.now_fn, FakeClock.sleep_fn, &clock));
    try std.testing.expectError(error.Invalid, Pacer.init(&pacer, 1, std.math.maxInt(usize), FakeClock.now_fn, FakeClock.sleep_fn, &clock));
    try Pacer.init(&pacer, 1, 1, FakeClock.now_fn, FakeClock.sleep_fn, &clock);
    try std.testing.expectError(error.Invalid, pacer.setRateMbps(0));
    try std.testing.expectEqual(@as(u64, 0), pacer.pace(1));
    try std.testing.expectEqual(@as(u64, 8000), pacer.pace(1));
}

test "rejects invalid input" {
    var clock = FakeClock{ .factor = 1 };
    var pacer = try newTestPacer(&clock, 1, 1);
    try std.testing.expectEqual(pace_failure, pacer.pace(std.math.maxInt(usize)));
    try std.testing.expectEqual(@as(u64, 0), clock.slept);
    try std.testing.expectEqual(@as(u64, 0), pacer.pace(1));
}

test "requires an advancing clock" {
    var clock = FakeClock{ .factor = 0 };
    var pacer = try newTestPacer(&clock, 1, 1);
    try std.testing.expectEqual(@as(u64, 0), pacer.pace(1));
    // Frozen clock: the sleep makes no progress, so the callback is incomplete.
    try std.testing.expectEqual(pace_failure, pacer.pace(1));
    try std.testing.expectError(error.IncompleteSleep, pacer.paceDetailed(1));
}

test "fractional credit is exact and the burst caps refill" {
    var clock = FakeClock{ .factor = 1 };
    var pacer = try newTestPacer(&clock, 3, 1); // 3 Mb/s = 3 bits per 1000 ns
    try std.testing.expectEqual(@as(u64, 0), pacer.pace(1));
    try std.testing.expectEqual(@as(u64, 2667), pacer.pace(1));
    try std.testing.expectEqual(@as(u64, 2667), pacer.pace(1));
    try std.testing.expectEqual(@as(u64, 2666), pacer.pace(1));
    try std.testing.expectEqual(@as(u64, 8000), clock.slept);
    clock.now += ns_per_sec;
    // One second at 3 Mb/s refills 3_000_000 bits, capped at the 8-bit burst.
    try std.testing.expectEqual(@as(u64, 0), pacer.pace(1));
    try std.testing.expectEqual(@as(u64, 2667), pacer.pace(1));
}

test "oversleep is credited" {
    var clock = FakeClock{ .factor = 2 };
    var pacer = try newTestPacer(&clock, 1, 1);
    try std.testing.expectEqual(@as(u64, 0), pacer.pace(1));
    try std.testing.expectEqual(@as(u64, 16000), pacer.pace(1));
    try std.testing.expectEqual(@as(u64, 0), pacer.pace(1));
}

test "rate change accrues at the old rate" {
    var clock = FakeClock{ .factor = 1 };
    var pacer = try newTestPacer(&clock, 1, 1); // 1 Mb/s, 8-bit burst
    try std.testing.expectEqual(@as(u64, 0), pacer.pace(1)); // drains the burst at t=0
    clock.now += 4000; // 4000 bits of credit at the old 1 Mb/s
    try pacer.setRateMbps(8);
    // Only 4 bits were accrued (old rate), so the packet waits for the other
    // 4 bits at 8 Mb/s: 500 ns. Accruing at the new rate would have made it free.
    try std.testing.expectEqual(@as(u64, 500), pacer.pace(1));
}

test "fractional remainder survives a rate change" {
    var clock = FakeClock{ .factor = 1 };
    var pacer = try newTestPacer(&clock, 1, 1); // 1 Mb/s, 8-bit burst
    try std.testing.expectEqual(@as(u64, 0), pacer.pace(1)); // drains the burst at t=0
    clock.now += 500; // at 1 Mb/s: 500_000_000 bits, no whole bit, all fractional
    try pacer.setRateMbps(1);
    // 8 bits at 1 Mb/s take 8000 ns, minus the 500 ns already credited.
    try std.testing.expectEqual(@as(u64, 7500), pacer.pace(1));
}

test "backwards clock is rejected without state change" {
    var clock = FakeClock{ .factor = 1 };
    clock.now = 10;
    var pacer = try newTestPacer(&clock, 1, 1);
    try std.testing.expectEqual(@as(u64, 0), pacer.pace(1)); // anchors the clock at 10
    clock.now = 5; // the pre-sleep reading goes backwards
    try std.testing.expectError(error.ClockBackwards, pacer.paceDetailed(1));
    try std.testing.expectError(error.ClockBackwards, pacer.setRateMbps(2));
    clock.now = 8010; // 8000 ns of credit: the next packet is free
    try std.testing.expectEqual(@as(u64, 0), pacer.pace(1));

    // The post-sleep reading goes backwards: the callback already slept but
    // the pacer state must not change.
    var pacer2 = try newTestPacer(&clock, 1, 1);
    clock.now = 100;
    try std.testing.expectEqual(@as(u64, 0), pacer2.pace(1)); // anchors at 100
    clock.calls = 0;
    clock.rewind_after_sleep = true;
    clock.rewind_to = 0;
    try std.testing.expectError(error.ClockBackwards, pacer2.paceDetailed(1));
    clock.rewind_after_sleep = false;
    // The failed call left the state alone, but its sleep advanced the clock,
    // so the next refill credits it and the following packet is free.
    try std.testing.expectEqual(@as(u64, 0), pacer2.paceDetailed(1));
}

test "delay overflow is rejected" {
    var clock = FakeClock{ .factor = 1 };
    // 1 Mb/s with a tiny burst: one 1-byte packet needs 8000 ns.
    var pacer = try newTestPacer(&clock, 1, 0);
    // A zero burst keeps tokens at zero and room at zero, so every packet is
    // pure deficit; the clock is anchored at zero.
    try std.testing.expectEqual(@as(u64, 8000), pacer.pace(1));
    // Anchoring the clock near the u64 ceiling makes the delay overflow.
    clock.now = std.math.maxInt(u64) - 1;
    try std.testing.expectEqual(pace_failure, pacer.pace(1));
    try std.testing.expectError(error.Overflow, pacer.paceDetailed(1));
}

// The C test file also covers prism_frame_diff; it lives in src/types.zig
// (test "frameDiff wraps like signed 32-bit subtraction") and is not
// duplicated here.
