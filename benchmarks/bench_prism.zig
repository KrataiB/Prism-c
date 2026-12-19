//! Micro-benchmarks (port of benchmarks/bench_prism.c): the five lossless
//! codecs end to end (encode + decode + byte-exact check) and P1
//! packetization. Emits one JSON line per measurement.

const std = @import("std");
const prism = @import("prism");

const geometry = prism.codec.geometry;
const lossless = prism.codec.lossless;
const p1 = prism.p1.wire;

const samples = 101;
const warmup = 10;
const pixels = 1920 * 16;

fn nowNs(io: std.Io) u64 {
    return @intCast(std.Io.Clock.awake.now(io).nanoseconds);
}

fn report(name: []const u8, times: *[samples]u64, bytes_per_sample: usize, working_bytes: usize) void {
    var total: u64 = 0;
    for (times) |t| total += t;
    std.mem.sort(u64, times, {}, std.sort.asc(u64));
    if (total == 0) {
        std.debug.print("measurement failed\n", .{});
        std.process.exit(1);
    }
    // RUSAGE_SELF is 0 on every supported platform (std exports no constant).
    const usage = std.posix.getrusage(0);
    var rss: u64 = @intCast(usage.maxrss);
    if (@import("builtin").os.tag != .macos) rss *= 1024;
    std.debug.print(
        "{{\"name\":\"{s}\",\"samples\":{d},\"bytes_per_sample\":{d},\"median_ns\":{d},\"p95_ns\":{d},\"MiB_per_s\":{d:.3},\"working_buffer_bytes\":{d},\"process_peak_rss_bytes\":{d}}}\n",
        .{
            name,             samples,
            bytes_per_sample, times[50],
            times[95],        @as(f64, @floatFromInt(bytes_per_sample)) * samples * 1e9 / @as(f64, @floatFromInt(total)) / 1048576.0,
            working_bytes,    rss,
        },
    );
}

pub fn main() !void {
    var threaded: std.Io.Threaded = .init(std.heap.page_allocator, .{});
    defer threaded.deinit();
    const io = threaded.io();

    const src = try std.heap.page_allocator.alloc(u8, pixels * 2);
    defer std.heap.page_allocator.free(src);
    const dst = try std.heap.page_allocator.alloc(u8, pixels * 2);
    defer std.heap.page_allocator.free(dst);
    const encoded = try std.heap.page_allocator.alloc(u8, geometry.t3_max_strip_bytes);
    defer std.heap.page_allocator.free(encoded);
    for (src, 0..) |*b, i| b.* = @truncate((i * 73 + i / 1920 * 19) % 256);

    const input: lossless.Strip = .{
        .width = 1920,
        .height = 16,
        .y = src[0..pixels],
        .u = src[pixels .. pixels * 3 / 2],
        .v = src[pixels * 3 / 2 .. pixels * 2],
        .y_stride = 1920,
        .u_stride = 960,
        .v_stride = 960,
    };
    const output: lossless.StripMut = .{
        .width = 1920,
        .height = 16,
        .y = dst[0..pixels],
        .u = dst[pixels .. pixels * 3 / 2],
        .v = dst[pixels * 3 / 2 .. pixels * 2],
        .y_stride = 1920,
        .u_stride = 960,
        .v_stride = 960,
    };

    const codecs = [_]geometry.LosslessCodec{ .l1, .l2, .l3, .t3, .t4 };
    var times: [samples]u64 = undefined;
    for (codecs) |codec| {
        for (0..samples + warmup) |i| {
            const start = nowNs(io);
            const len = try lossless.encode(codec, 0, input, encoded);
            try lossless.decode(codec, 0, encoded[0..len], output);
            const elapsed = nowNs(io) - start;
            if (!std.mem.eql(u8, src, dst)) return error.BenchmarkCheckFailed;
            if (i >= warmup) times[i - warmup] = elapsed;
        }
        report(@tagName(codec), &times, pixels * 2, pixels * 4 + geometry.t3_max_strip_bytes);
    }

    var packet: [p1.max_packet]u8 = undefined;
    const count = p1.fragCount(pixels * 2);
    for (0..samples + warmup) |i| {
        const start = nowNs(io);
        for (0..100) |_| {
            for (0..count) |f| {
                _ = try p1.encodeOriginal(0, @intCast(f), 1, src, pixels * 2, &packet);
            }
            _ = try p1.encodeParity(0, 1, src, pixels * 2, &packet);
        }
        if (i >= warmup) times[i - warmup] = nowNs(io) - start;
    }
    report("P1 packetization", &times, pixels * 2 * 100, pixels * 2 + packet.len);
}
