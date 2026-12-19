//! Noise rev 34 fixed-seed vector helper.
//!
//! Prints `key=value` lines for one suite id (1..4) so
//! tests/interop/verify_noise_interop.py can cross-check an independent
//! implementation against tests/fixtures/noise.json.
//!
//! Build from the repository root with `zig build`, then run
//! `zig-out/bin/noise_vector <1..4>` (or `zig build noise-vector -- <1..4>`).

const std = @import("std");
const prism = @import("prism");
const noise = prism.session.noise;
const keys = prism.media.keys;

fn printHexLine(w: *std.Io.Writer, label: []const u8, buf: []const u8) !void {
    try w.print("{s}=", .{label});
    for (buf) |b| try w.print("{x:0>2}", .{b});
    try w.writeAll("\n");
}

fn cmdNoiseVector(w: *std.Io.Writer, suite_arg: []const u8) !u8 {
    const sid_int = std.fmt.parseInt(u32, suite_arg, 10) catch {
        try w.print("suite_id must be 1..4\n", .{});
        return 1;
    };
    if (sid_int < 1 or sid_int > 4) {
        try w.print("suite_id must be 1..4\n", .{});
        return 1;
    }
    const suite: prism.protocol.CipherSuite = @fromBackingInt(@intCast(sid_int));

    // Fixed deterministic seeds for cross-implementation Noise rev 34 verification.
    const is_kp = noise.testKeypairIncrement(0x10);
    const rs_kp = noise.testKeypairIncrement(0x30);
    const ie_priv = noise.testSecretIncrement(0x50);
    const re_priv = noise.testSecretIncrement(0x70);
    const psk = noise.testSecretIncrement(0x90);

    const confirm_code: u32 = 123456;
    const prologue = noise.buildPrologue(is_kp.public, rs_kp.public, confirm_code);
    const pay1 = "prism-p3-msg1-test";
    const pay2 = "prism-p3-msg2-test";

    const is_psk = noise.isPskSuite(suite);
    var init_ns = noise.Handshake.init(suite, true, is_kp, rs_kp.public, if (is_psk) psk else null, prologue) catch {
        try w.print("noise init failed\n", .{});
        return 1;
    };
    defer init_ns.zeroize();
    var resp_ns = noise.Handshake.init(suite, false, rs_kp, null, if (is_psk) psk else null, prologue) catch {
        try w.print("noise init failed\n", .{});
        return 1;
    };
    defer resp_ns.zeroize();
    init_ns.setEphemeral(ie_priv);
    resp_ns.setEphemeral(re_priv);

    var msg1: [256]u8 = undefined;
    var msg2: [256]u8 = undefined;
    var dec1: [256]u8 = undefined;
    var dec2: [256]u8 = undefined;
    var msg1_len: usize = 0;
    var msg2_len: usize = 0;
    handshake: {
        msg1_len = init_ns.writeMsg1(pay1, &msg1) catch break :handshake;
        _ = resp_ns.readMsg1(msg1[0..msg1_len], is_kp.public, &dec1) catch break :handshake;
        msg2_len = resp_ns.writeMsg2(pay2, &msg2) catch break :handshake;
        _ = init_ns.readMsg2(msg2[0..msg2_len], &dec2) catch break :handshake;

        var secrets = noise.deriveMediaSecrets(init_ns.h, init_ns.c1, init_ns.c2);
        defer secrets.zeroize();
        var ks: keys.MediaContext = .{};
        defer keys.zeroizeAll(&ks);
        keys.init(&ks, &secrets.master, &secrets.media_salt, secrets.session_id, noise.suiteToP2Aead(suite), 0, 0) catch break :handshake;

        try w.print("suite={d}\n", .{sid_int});
        try w.print("protocol={s}\n", .{noise.protocolName(suite).?});
        try printHexLine(w, "prologue", &prologue);
        try printHexLine(w, "is_pub", &is_kp.public);
        try printHexLine(w, "rs_pub", &rs_kp.public);
        try printHexLine(w, "msg1", msg1[0..msg1_len]);
        try printHexLine(w, "msg2", msg2[0..msg2_len]);
        try printHexLine(w, "h", &init_ns.h);
        try printHexLine(w, "c1", &init_ns.c1);
        try printHexLine(w, "c2", &init_ns.c2);
        try printHexLine(w, "master", &secrets.master);
        try printHexLine(w, "media_salt", &secrets.media_salt);
        try w.print("session_id={x:0>8}\n", .{secrets.session_id});
        try printHexLine(w, "epoch0_key", ks.cur_key[0..ks.key_len]);
        return 0;
    }
    try w.print("noise handshake failed\n", .{});
    return 1;
}

pub fn main(init: std.process.Init) !u8 {
    var it = init.minimal.args.iterate();
    _ = it.skip(); // program name
    const suite_arg = it.next() orelse {
        try std.Io.File.stderr().writeStreamingAll(init.io, "Usage: noise_vector <1..4>\n");
        return 1;
    };
    if (it.next() != null) {
        try std.Io.File.stderr().writeStreamingAll(init.io, "Usage: noise_vector <1..4>\n");
        return 1;
    }
    var buf: [4096]u8 = undefined;
    var w = std.Io.Writer.fixed(&buf);
    const rc = cmdNoiseVector(&w, suite_arg) catch 1;
    try std.Io.File.stdout().writeStreamingAll(init.io, w.buffered());
    return rc;
}
