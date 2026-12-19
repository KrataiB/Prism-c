//! UDP end-to-end integration test (port of tests/integration/test_udp_e2e.c).
//!
//! Runs the full lifecycle over real loopback UDP: P3 handshake with a cookie
//! retry, P2.1 strip transmission with one dropped fragment repaired by XOR,
//! unrecoverable loss producing a stale-IDR feedback, epoch advance and a
//! clean CLOSE. Requires the POSIX adapter (sockets and the monotonic clock)
//! and is therefore not part of the pure protocol build.

const std = @import("std");
const prism = @import("prism");
const udp = @import("udp.zig");

const session = prism.session.session_mod;
const admission = prism.session.admission;
const negotiation = prism.session.negotiation;
const protocol = prism.protocol;
const media_rx = prism.media.receiver;
const media_tx = prism.media.sender;
const wire = prism.media.wire;
const keys = prism.media.keys;
const geometry = prism.codec.geometry;
const control = prism.session.control;
const crypto = prism.crypto;

/// Sends each sealed datagram over UDP, dropping selected packet indices to
/// simulate loss.
const EmitCtx = struct {
    sock: *const udp.Socket,
    dst: udp.Address,
    pkt_idx: usize = 0,
    drop_at_a: ?usize = null,
    drop_at_b: ?usize = null,

    fn emit(user: ?*anyopaque, pkt: []const u8) prism.types.Status!void {
        const self: *EmitCtx = @ptrCast(@alignCast(user.?));
        const idx = self.pkt_idx;
        self.pkt_idx += 1;
        if (idx == self.drop_at_a or idx == self.drop_at_b) return;
        try self.sock.send(self.dst, pkt);
    }
};

const RxCtx = struct {
    completed: usize = 0,
    repaired: usize = 0,
    last_frame: u32 = 0,
    last_data: [4096]u8 = undefined,
    last_size: usize = 0,

    fn onStrip(user: ?*anyopaque, ev: *const media_rx.StripEvent) void {
        const self: *RxCtx = @ptrCast(@alignCast(user.?));
        self.completed += 1;
        if (ev.repaired) self.repaired += 1;
        self.last_frame = ev.frame_id;
        if (ev.size <= self.last_data.len) {
            @memcpy(self.last_data[0..ev.size], ev.data);
            self.last_size = ev.size;
        }
    }
};

test "udp e2e full lifecycle" {
    var threaded: std.Io.Threaded = .init(std.testing.allocator, .{});
    defer threaded.deinit();
    const io = threaded.io();

    var tx = try udp.Socket.open(io, "127.0.0.1", 0, false, udp.default_rcvbuf_bytes);
    defer tx.close();
    var rx = try udp.Socket.open(io, "127.0.0.1", 0, false, udp.default_rcvbuf_bytes);
    defer rx.close();
    const rx_addr = try udp.Address.parseIpv4("127.0.0.1", try rx.localPort());

    // 1. Full P3 handshake with cookie retry, suite 4 (IKpsk2 ChaChaPoly).
    var rand = std.Random.DefaultPrng.init(0x5151_5152);
    var tkp_seed: [32]u8 = undefined;
    var rkp_seed: [32]u8 = undefined;
    rand.random().bytes(&tkp_seed);
    rand.random().bytes(&rkp_seed);
    const tkp = crypto.X25519.KeyPair.generateDeterministic(tkp_seed);
    const rkp = crypto.X25519.KeyPair.generateDeterministic(rkp_seed);
    const t_pair: crypto.KeyPair = .{ .secret = tkp.secret_key, .public = tkp.public_key };
    const r_pair: crypto.KeyPair = .{ .secret = rkp.secret_key, .public = rkp.public_key };
    var psk: [32]u8 = undefined;
    rand.random().bytes(&psk);

    const tp: negotiation.Params = .{
        .version = protocol.p3_version,
        .role = @backingInt(protocol.Role.source),
        .codec_profiles = @as(u16, 1) << @backingInt(protocol.CodecProfile.raw),
        .width = 1920,
        .height = 1080,
        .fps_num = 60,
        .fps_den = 1,
        .pixfmt = @backingInt(protocol.PixelFormat.yuv422p),
        .strip_count = 9,
        .geometry_id = @backingInt(protocol.GeometryId.standard),
        .mtu_width = 1390,
        .pacing_open_mbps = 350,
        .pacing_steady_mbps = 250,
        .flags = protocol.NegFlag.require_auth | protocol.NegFlag.encrypt | protocol.NegFlag.psk_used,
        .capabilities = protocol.Capability.feedback_ext | protocol.Capability.cookie_supported,
    };
    var rp = tp;
    rp.role = @backingInt(protocol.Role.sink);

    var ts = try session.Session.create(&.{
        .is_initiator = true,
        .suite = .ikpsk2_chachapoly,
        .local_static = t_pair,
        .peer_static = r_pair.public,
        .psk = psk,
        .local_params = tp,
    });
    defer ts.zeroize();
    var rs = try session.Session.create(&.{
        .is_initiator = false,
        .suite = .ikpsk2_chachapoly,
        .local_static = r_pair,
        .peer_static = t_pair.public,
        .psk = psk,
        .local_params = rp,
        .require_cookie = true,
    });
    defer rs.zeroize();
    var adm = admission.Admission.create(io, udp.monotonicNs(io));

    var b1: [2048]u8 = undefined;
    var b2: [2048]u8 = undefined;
    const now = udp.monotonicNs(io);

    var l = try ts.start(io, now, &b1);
    try tx.send(rx_addr, b1[0..l]);

    var m = (try rx.receiveTimeout(&b1, 500)).?;
    // The cookie is missing on the first HELLO_INIT: the responder answers
    // HELLO_RETRY and reports P3_Cookie.
    const peer_a = m.from.peer();
    var retry_len: usize = 0;
    try std.testing.expectError(
        error.P3_Cookie,
        rs.onHelloInit(io, m.data, &peer_a, &adm, now, &b2),
    );
    retry_len = 8 + protocol.hs_cookie_size;
    try std.testing.expectEqual(@backingInt(protocol.HsType.hello_retry), b2[4]);
    try rx.send(m.from, b2[0..retry_len]);

    m = (try tx.receiveTimeout(&b1, 500)).?;
    l = try ts.onHelloRetry(m.data, now, &b2);
    try tx.send(rx_addr, b2[0..l]);

    m = (try rx.receiveTimeout(&b1, 500)).?;
    const peer_b = m.from.peer();
    l = try rs.onHelloInit(io, m.data, &peer_b, &adm, now, &b2);
    try rx.send(m.from, b2[0..l]);

    m = (try tx.receiveTimeout(&b1, 500)).?;
    l = try ts.onHelloResp(m.data, now, &b2);
    try tx.send(rx_addr, b2[0..l]);

    m = (try rx.receiveTimeout(&b1, 500)).?;
    _ = try control.onControl(&rs, m.data, now, &b2);
    try std.testing.expectEqual(session.State.established, rs.getState());
    try std.testing.expectEqual(session.State.established, ts.getState());

    var ts_media: ?*keys.MediaContext = null;
    var rs_media: ?*keys.MediaContext = null;
    try ts.getMedia(&ts_media);
    try rs.getMedia(&rs_media);
    const ts_sid = ts_media.?.session_id;
    const rs_sid = rs_media.?.session_id;
    try std.testing.expectEqual(ts_sid, rs_sid);

    // 2. 3-fragment strip with fragment 1 dropped: the receiver repairs by XOR.
    var rctx: RxCtx = .{};
    var p2rx: ?*media_rx.Receiver = null;
    try media_rx.create(std.testing.allocator, &.{
        .session_id = rs_sid,
        .profile = @backingInt(protocol.CodecProfile.raw),
        .strip_count = 9,
        .mtu_width = 1390,
        .max_strip_size = 4096,
        .require_auth = true,
        .support_feedback_ext = true,
        .on_strip = RxCtx.onStrip,
        .user = &rctx,
    }, &p2rx);
    defer media_rx.destroy(p2rx);

    var payload: [3500]u8 = undefined;
    for (&payload, 0..) |*p, i| p.* = @truncate(i * 17 + 3);

    const tcfg: media_tx.Config = .{
        .session_id = ts_sid,
        .profile = @backingInt(protocol.CodecProfile.raw),
        .strip_count = 9,
        .mtu_width = 1390,
        .flags = protocol.Flags.auth | protocol.Flags.encrypted,
    };
    const strip: media_tx.Strip = .{ .strip_id = 0, .data = &payload, .is_idr = true };
    var ectx: EmitCtx = .{ .sock = &tx, .dst = rx_addr, .drop_at_a = 1 };
    try media_tx.sendStrip(&tcfg, ts_media, 0, 0, &strip, true, EmitCtx.emit, &ectx);

    while (try rx.receiveTimeout(&b1, 50)) |msg| {
        try media_rx.ingest(p2rx.?, msg.data, rs_media, now);
    }
    try std.testing.expectEqual(@as(usize, 1), rctx.completed);
    try std.testing.expectEqual(@as(usize, 1), rctx.repaired);
    try std.testing.expectEqual(payload.len, rctx.last_size);
    try std.testing.expectEqualSlices(u8, &payload, rctx.last_data[0..rctx.last_size]);

    // 3. Unrecoverable double loss on frame 1: expiry marks the strip stale and
    //    the FEEDBACK stale_idr_mask carries it.
    ectx.pkt_idx = 0;
    ectx.drop_at_a = 0;
    ectx.drop_at_b = 1;
    try media_tx.sendStrip(&tcfg, ts_media, 1, 1500, &strip, true, EmitCtx.emit, &ectx);
    while (try rx.receiveTimeout(&b1, 50)) |msg| {
        try media_rx.ingest(p2rx.?, msg.data, rs_media, now);
    }
    media_rx.expire(p2rx.?, 2);
    var fb: wire.Feedback = .{};
    media_rx.getFeedback(p2rx.?, 1, &fb);
    try std.testing.expect((fb.stale_idr_mask & 1) != 0);

    try wire.encodeFeedback(&fb, 1, protocol.Flags.auth | protocol.Flags.encrypted, 1390, rs_media, &b1, &l);
    var dfb: wire.Feedback = .{};
    var fb_seq: u32 = 0;
    try wire.decodeFeedback(b1[0..l], ts_media, now, true, &dfb, &fb_seq);
    try std.testing.expect((dfb.stale_idr_mask & 1) != 0);
    try std.testing.expect(geometry.shouldCodeIdr(2, 0, geometry.default_refresh_k, dfb.stale_idr_mask));

    // 4. EPOCH_ADVANCE over UDP.
    l = try control.rotateEpoch(&ts, now, &b1);
    try tx.send(rx_addr, b1[0..l]);
    m = (try rx.receiveTimeout(&b1, 200)).?;
    _ = try control.onControl(&rs, m.data, now, &b2);
    try std.testing.expectEqual(@as(u8, 1), rs_media.?.current_epoch);

    // 5. Clean CLOSE.
    l = try ts.close(0, now, &b1);
    try tx.send(rx_addr, b1[0..l]);
    m = (try rx.receiveTimeout(&b1, 200)).?;
    _ = try control.onControl(&rs, m.data, now, &b2);
    try std.testing.expectEqual(session.State.idle, rs.getState());
}
