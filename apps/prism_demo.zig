//! Demo CLI (port of apps/prism_demo/main.c): `keygen`, `pair` and a real-UDP
//! `loopback` stream that exercises the whole stack end to end.

const std = @import("std");
const prism = @import("prism");
const posix = @import("posix");

const udp = posix.udp;
const session = prism.session.session_mod;
const admission = prism.session.admission;
const negotiation = prism.session.negotiation;
const control = prism.session.control;
const identity = prism.session.identity;
const media_rx = prism.media.receiver;
const media_tx = prism.media.sender;
const keys = prism.media.keys;
const geometry = prism.codec.geometry;
const lossless = prism.codec.lossless;
const crypto = prism.crypto;
const protocol = prism.protocol;

const W = geometry.width_1080p;
const H = geometry.height_1080p;
const CW = W / 2;
const strips = geometry.strips_1080p;
/// Tallest strip row span (T3/T4 geometry), bounding the decode scratch.
const max_strip_height: usize = 149;

fn usage() void {
    std.debug.print(
        "Usage:\n" ++
            "  prism_demo keygen\n" ++
            "  prism_demo pair <pk_a_hex> <pk_b_hex>\n" ++
            "  prism_demo loopback [--frames N] [--drop-rate P] [--profile t4|l3|l2|raw] [--suite 1..4]\n",
        .{},
    );
}

fn out(io: std.Io, comptime fmt: []const u8, args: anytype) !void {
    var buf: [512]u8 = undefined;
    var w = std.Io.File.stdout().writer(io, &buf);
    try w.interface.print(fmt, args);
    try w.interface.flush();
}

fn cmdKeygen(io: std.Io) !void {
    var kp = identity.generateKeypair(io);
    defer identity.zeroizeKeypair(&kp);
    var fp: [identity.fingerprint_len + 1]u8 = undefined;
    identity.fingerprint(kp.public, &fp);
    var pub_hex: [65]u8 = undefined;
    var priv_hex: [65]u8 = undefined;
    identity.hexEncode(&kp.public, &pub_hex);
    identity.hexEncode(&kp.secret, &priv_hex);
    defer crypto.zeroize(&priv_hex);
    try out(io, "public:      {s}\nfingerprint: {s}\nprivate:     {s}\n", .{
        pub_hex[0..64], fp[0..identity.fingerprint_len], priv_hex[0..64],
    });
}

fn cmdPair(io: std.Io, a: []const u8, b: []const u8) !void {
    var pk_a: [32]u8 = undefined;
    var pk_b: [32]u8 = undefined;
    identity.hexDecodeLower(a, &pk_a) catch return error.InvalidHex;
    identity.hexDecodeLower(b, &pk_b) catch return error.InvalidHex;
    try out(io, "{d:0>6}\n", .{identity.pairingCode(pk_a, pk_b)});
}

const LoopbackTx = struct {
    sock: *const udp.Socket,
    dst: udp.Address,
    drop_rate: f64,
    rng: u32 = 0x1234_5678,
    sent_pkts: u64 = 0,
    dropped_pkts: u64 = 0,

    fn xorshift32(state: *u32) u32 {
        var x = state.*;
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        state.* = x;
        return x;
    }

    fn emit(user: ?*anyopaque, pkt: []const u8) prism.types.Status!void {
        const self: *LoopbackTx = @ptrCast(@alignCast(user.?));
        self.sent_pkts += 1;
        if (self.drop_rate > 0.0) {
            const r = @as(f64, @floatFromInt(xorshift32(&self.rng) & 0xFFFFFF)) / @as(f64, 0x1000000);
            if (r < self.drop_rate) {
                self.dropped_pkts += 1;
                return;
            }
        }
        try self.sock.send(self.dst, pkt);
    }
};

const LoopbackRx = struct {
    profile: protocol.CodecProfile,
    orig_y: []const u8,
    orig_u: []const u8,
    orig_v: []const u8,
    strips_ok: u64 = 0,
    strips_repaired: u64 = 0,
    pixel_errors: u64 = 0,

    fn onStrip(user: ?*anyopaque, ev: *const media_rx.StripEvent) void {
        const self: *LoopbackRx = @ptrCast(@alignCast(user.?));
        const g = geometry.stripGeom(geometry.geometryForProfile(self.profile), ev.strip_id) catch {
            self.pixel_errors += 1;
            return;
        };
        const row = @as(usize, g.row_start);
        const h = @as(usize, g.height);
        const cw = CW;
        if (self.profile == .raw) {
            const y_sz = h * W;
            const c_sz = h * cw;
            if (ev.size != y_sz + 2 * c_sz or
                !std.mem.eql(u8, ev.data[0..y_sz], self.orig_y[row * W ..][0..y_sz]) or
                !std.mem.eql(u8, ev.data[y_sz..][0..c_sz], self.orig_u[row * cw ..][0..c_sz]) or
                !std.mem.eql(u8, ev.data[y_sz + c_sz ..][0..c_sz], self.orig_v[row * cw ..][0..c_sz]))
            {
                self.pixel_errors += 1;
            }
        } else {
            const lc: geometry.LosslessCodec = switch (self.profile) {
                .l3 => .l3,
                .l2 => .l2,
                else => .t4,
            };
            var dy: [max_strip_height * W]u8 = undefined;
            var du: [max_strip_height * CW]u8 = undefined;
            var dv: [max_strip_height * CW]u8 = undefined;
            const planes: lossless.StripMut = .{
                .width = W,
                .height = g.height,
                .y = dy[0 .. h * W],
                .u = du[0 .. h * cw],
                .v = dv[0 .. h * cw],
                .y_stride = W,
                .u_stride = cw,
                .v_stride = cw,
            };
            if (lossless.decode(lc, ev.strip_id, ev.data, planes)) |_| {
                if (!std.mem.eql(u8, dy[0 .. h * W], self.orig_y[row * W ..][0 .. h * W]) or
                    !std.mem.eql(u8, du[0 .. h * cw], self.orig_u[row * cw ..][0 .. h * cw]) or
                    !std.mem.eql(u8, dv[0 .. h * cw], self.orig_v[row * cw ..][0 .. h * cw]))
                {
                    self.pixel_errors += 1;
                }
            } else |_| {
                self.pixel_errors += 1;
            }
        }
        self.strips_ok += 1;
        if (ev.repaired) self.strips_repaired += 1;
    }
};

fn cmdLoopback(io: std.Io, allocator: std.mem.Allocator, args: []const []const u8) !u8 {
    var frames: u32 = 8;
    var drop_rate: f64 = 0.0;
    var profile: protocol.CodecProfile = .t4;
    var suite: protocol.CipherSuite = .ik_aesgcm;

    var i: usize = 0;
    while (i < args.len) : (i += 1) {
        const arg = args[i];
        if (std.mem.eql(u8, arg, "--frames") and i + 1 < args.len) {
            i += 1;
            frames = std.fmt.parseInt(u32, args[i], 10) catch return error.BadArgument;
        } else if (std.mem.eql(u8, arg, "--drop-rate") and i + 1 < args.len) {
            i += 1;
            drop_rate = std.fmt.parseFloat(f64, args[i]) catch return error.BadArgument;
        } else if (std.mem.eql(u8, arg, "--profile") and i + 1 < args.len) {
            i += 1;
            profile = std.meta.stringToEnum(protocol.CodecProfile, args[i]) orelse return error.BadArgument;
        } else if (std.mem.eql(u8, arg, "--suite") and i + 1 < args.len) {
            i += 1;
            const sv = std.fmt.parseInt(u8, args[i], 10) catch return error.BadArgument;
            if (sv < 1 or sv > 4) return error.BadArgument;
            suite = @fromBackingInt(@intCast(sv));
        }
    }

    var tx = try udp.Socket.open(io, "127.0.0.1", 0, false, udp.default_rcvbuf_bytes);
    defer tx.close();
    var rx = try udp.Socket.open(io, "127.0.0.1", 0, false, udp.default_rcvbuf_bytes);
    defer rx.close();
    const rx_addr = try udp.Address.parseIpv4("127.0.0.1", try rx.localPort());

    // P3 handshake with cookie retry over real UDP loopback.
    var tx_kp = identity.generateKeypair(io);
    defer identity.zeroizeKeypair(&tx_kp);
    var rx_kp = identity.generateKeypair(io);
    defer identity.zeroizeKeypair(&rx_kp);
    var psk: [32]u8 = undefined;
    io.random(&psk);
    defer crypto.zeroize(&psk);
    const is_psk = suite == .ikpsk2_aesgcm or suite == .ikpsk2_chachapoly;

    const geom_id = geometry.geometryForProfile(profile);
    const params: negotiation.Params = .{
        .version = protocol.p3_version,
        .role = @backingInt(protocol.Role.source),
        .codec_profiles = @as(u16, 1) << @backingInt(profile),
        .width = W,
        .height = H,
        .fps_num = 60,
        .fps_den = 1,
        .pixfmt = @backingInt(protocol.PixelFormat.yuv422p),
        .strip_count = strips,
        .geometry_id = @backingInt(geom_id),
        .mtu_width = protocol.p2_default_mtu_width,
        .pacing_open_mbps = 350,
        .pacing_steady_mbps = 250,
        .flags = protocol.NegFlag.require_auth | protocol.NegFlag.encrypt |
            (if (is_psk) protocol.NegFlag.psk_used else 0),
        .capabilities = protocol.Capability.feedback_ext | protocol.Capability.cookie_supported,
    };
    var resp_params = params;
    resp_params.role = @backingInt(protocol.Role.sink);

    var init_s = try session.Session.create(&.{
        .is_initiator = true,
        .suite = suite,
        .local_static = tx_kp,
        .peer_static = rx_kp.public,
        .psk = if (is_psk) psk else null,
        .local_params = params,
    });
    defer init_s.zeroize();
    var resp_s = try session.Session.create(&.{
        .is_initiator = false,
        .suite = suite,
        .local_static = rx_kp,
        .peer_static = tx_kp.public,
        .psk = if (is_psk) psk else null,
        .local_params = resp_params,
        .require_cookie = true,
    });
    defer resp_s.zeroize();
    var adm = admission.Admission.create(io, udp.monotonicNs(io));
    defer adm.destroy();

    var buf: [protocol.p2_max_packet]u8 = undefined;
    var reply: [protocol.p2_max_packet]u8 = undefined;
    const now = udp.monotonicNs(io);

    var blen = try init_s.start(io, now, &buf);
    try tx.send(rx_addr, buf[0..blen]);

    // HELLO_INIT -> HELLO_RETRY -> HELLO_INIT(cookie) -> HELLO_RESP -> HELLO_CONFIRM
    var m = (try rx.receiveTimeout(&buf, 1000)) orelse return error.NoPacket;
    var peer = m.from.peer();
    if (resp_s.onHelloInit(io, m.data, &peer, &adm, now, &reply)) |_| {
        return error.UnexpectedHelloResp;
    } else |err| switch (err) {
        error.P3_Cookie => {},
        else => return err,
    }
    try rx.send(m.from, reply[0 .. 8 + protocol.hs_cookie_size]);

    m = (try tx.receiveTimeout(&buf, 1000)) orelse return error.NoPacket;
    blen = try init_s.onHelloRetry(m.data, now, &reply);
    try tx.send(rx_addr, reply[0..blen]);

    m = (try rx.receiveTimeout(&buf, 1000)) orelse return error.NoPacket;
    peer = m.from.peer();
    blen = try resp_s.onHelloInit(io, m.data, &peer, &adm, now, &reply);
    try rx.send(m.from, reply[0..blen]);

    m = (try tx.receiveTimeout(&buf, 1000)) orelse return error.NoPacket;
    blen = try init_s.onHelloResp(m.data, now, &reply);
    try tx.send(rx_addr, reply[0..blen]);

    m = (try rx.receiveTimeout(&buf, 1000)) orelse return error.NoPacket;
    _ = try control.onControl(&resp_s, m.data, now, &reply);
    if (resp_s.getState() != .established) return error.HandshakeFailed;

    var init_media: ?*keys.MediaContext = null;
    var resp_media: ?*keys.MediaContext = null;
    try init_s.getMedia(&init_media);
    try resp_s.getMedia(&resp_media);
    var fp: [identity.fingerprint_len + 1]u8 = undefined;
    identity.fingerprint(rx_kp.public, &fp);
    try out(io, "P3 session ESTABLISHED: session_id=0x{x:0>8} suite={d} peer={s}\n", .{
        init_media.?.session_id, @backingInt(suite), fp[0..identity.fingerprint_len],
    });

    // Synthesize a 1080p 8-bit 4:2:2 picture: vertical bars with structured
    // detail that the lossless codecs compress cleanly.
    const y = try allocator.alloc(u8, @as(usize, W) * H);
    defer allocator.free(y);
    const u = try allocator.alloc(u8, @as(usize, CW) * H);
    defer allocator.free(u);
    const v = try allocator.alloc(u8, @as(usize, CW) * H);
    defer allocator.free(v);
    for (0..H) |r| {
        for (0..W) |c| {
            const bar: u8 = @truncate(((c / 240) * 28) & 0xFF);
            y[r * W + c] = bar +% @as(u8, @truncate((c ^ r) & 3));
        }
        for (0..CW) |c| {
            u[r * CW + c] = @truncate(100 + (c / 120) * 16 + (c & 3));
            v[r * CW + c] = @truncate(128 + (c / 120) * 8 + (r & 3));
        }
    }

    const max_coded: usize = if (profile == .raw)
        @as(usize, max_strip_height) * (W + 2 * CW)
    else
        geometry.t3_max_strip_bytes;
    var strip_bufs: [strips][]u8 = undefined;
    var have: usize = 0;
    defer for (strip_bufs[0..have]) |sb| allocator.free(sb);
    var strip_sizes: [strips]u32 = undefined;

    while (have < strips) : (have += 1) {
        const b = have;
        strip_bufs[b] = try allocator.alloc(u8, max_coded);
        const g = try geometry.stripGeom(geom_id, @intCast(b));
        const row = @as(usize, g.row_start);
        const h = @as(usize, g.height);
        if (profile == .raw) {
            const ys = h * W;
            const cs = h * CW;
            @memcpy(strip_bufs[b][0..ys], y[row * W ..][0..ys]);
            @memcpy(strip_bufs[b][ys..][0..cs], u[row * CW ..][0..cs]);
            @memcpy(strip_bufs[b][ys + cs ..][0..cs], v[row * CW ..][0..cs]);
            strip_sizes[b] = @intCast(ys + 2 * cs);
        } else {
            const lc: geometry.LosslessCodec = switch (profile) {
                .t4 => .t4,
                .l3 => .l3,
                else => .l2,
            };
            strip_sizes[b] = @intCast(try lossless.encode(lc, @intCast(b), .{
                .width = W,
                .height = g.height,
                .y = y[row * W ..][0 .. h * W],
                .u = u[row * CW ..][0 .. h * CW],
                .v = v[row * CW ..][0 .. h * CW],
                .y_stride = W,
                .u_stride = CW,
                .v_stride = CW,
            }, strip_bufs[b]));
        }
    }

    var max_strip_sz: u32 = 0;
    for (strip_sizes) |sz| max_strip_sz = @max(max_strip_sz, sz);

    var rctx: LoopbackRx = .{ .profile = profile, .orig_y = y, .orig_u = u, .orig_v = v };
    var p2rx: ?*media_rx.Receiver = null;
    try media_rx.create(allocator, &.{
        .session_id = resp_media.?.session_id,
        .profile = @backingInt(profile),
        .strip_count = strips,
        .mtu_width = protocol.p2_default_mtu_width,
        .max_strip_size = max_strip_sz,
        .require_auth = true,
        .support_feedback_ext = true,
        .on_strip = LoopbackRx.onStrip,
        .user = &rctx,
    }, &p2rx);
    defer media_rx.destroy(p2rx);

    var tctx: LoopbackTx = .{ .sock = &tx, .dst = rx_addr, .drop_rate = drop_rate };
    const txcfg: media_tx.Config = .{
        .session_id = init_media.?.session_id,
        .profile = @backingInt(profile),
        .strip_count = strips,
        .mtu_width = protocol.p2_default_mtu_width,
        .flags = protocol.Flags.auth | protocol.Flags.encrypted,
        .use_lpt = true,
    };

    var tstrips: [strips]media_tx.Strip = undefined;
    for (0..frames) |f| {
        for (0..strips) |b| {
            tstrips[b] = .{
                .strip_id = @intCast(b),
                .data = strip_bufs[b][0..strip_sizes[b]],
                .is_idr = true,
                .est_decode_us = 100 + @as(u32, @intCast(b)) * 10,
            };
        }
        try media_tx.sendFrame(&txcfg, init_media, @intCast(f), @intCast(f * 1500), &tstrips, LoopbackTx.emit, &tctx);
        const frame_now = udp.monotonicNs(io);
        while (try rx.receiveTimeout(&buf, 5)) |msg| {
            // The parity datagram that trails a strip already completed by its
            // data fragments is reported as a duplicate; that is a normal
            // outcome (status 0), not a stream failure.
            media_rx.ingest(p2rx.?, msg.data, resp_media, frame_now) catch |err| switch (err) {
                error.P2_Old, error.P2_Dup, error.P2_Stale => {},
                else => return err,
            };
        }
    }

    // Clean CLOSE.
    const close_now = udp.monotonicNs(io);
    if (init_s.close(0, close_now, &buf)) |clen| {
        try tx.send(rx_addr, buf[0..clen]);
        if (try rx.receiveTimeout(&buf, 100)) |msg| {
            _ = control.onControl(&resp_s, msg.data, close_now, &reply) catch {};
        }
    } else |_| {}

    try out(
        io,
        "Frames: {d} | Strips OK: {d}/{d} | Repaired (XOR): {d} | Sent pkts: {d} | Dropped: {d} | Pixel errors: {d}\n",
        .{
            frames,         rctx.strips_ok,    @as(u64, frames) * strips, rctx.strips_repaired,
            tctx.sent_pkts, tctx.dropped_pkts, rctx.pixel_errors,
        },
    );
    return if (rctx.pixel_errors == 0) 0 else 1;
}

pub fn main(init: std.process.Init) !u8 {
    const io = init.io;
    var it = std.process.Args.iterate(init.minimal.args);
    _ = it.next(); // program name
    const cmd = it.next() orelse {
        usage();
        return 1;
    };
    if (std.mem.eql(u8, cmd, "keygen")) {
        try cmdKeygen(io);
        return 0;
    }
    if (std.mem.eql(u8, cmd, "pair")) {
        const a = it.next() orelse return badArgs();
        const b = it.next() orelse return badArgs();
        try cmdPair(io, a, b);
        return 0;
    }
    if (std.mem.eql(u8, cmd, "loopback")) {
        var rest: [32][]const u8 = undefined;
        var n: usize = 0;
        while (it.next()) |arg| : (n += 1) {
            if (n == rest.len) return badArgs();
            rest[n] = arg;
        }
        return cmdLoopback(io, init.gpa, rest[0..n]) catch |err| {
            std.debug.print("loopback failed: {s}\n", .{@errorName(err)});
            return 1;
        };
    }
    return badArgs();
}

fn badArgs() u8 {
    std.debug.print("unknown command or bad args\n", .{});
    return 1;
}
