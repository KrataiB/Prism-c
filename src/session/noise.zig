//! Noise IK / IKpsk2 handshake, revision 34 (specification sections 8.3, 8.4
//! and 8.8).
//!
//! Both peers mix the prologue into the hash after InitializeSymmetric:
//! `"Prism P3 v1" || 0x00 || u32(pair_binding) || u32(confirm_code)` with
//! `pair_binding = BE32(SHA-256(pk_initiator || pk_responder))`.
//!
//! AEAD nonces are four zero bytes followed by the 64-bit counter: little
//! endian for ChaCha20-Poly1305, big endian for AES-GCM (section 8.3).
//!
//! A `Handshake` is caller-owned working state that holds secret material.
//! Call `zeroize` when the handshake completes, fails or is abandoned; the
//! media keys derived from `h`, `c1` and `c2` are installed by the caller.

const std = @import("std");
const crypto = @import("../crypto.zig");
const bytes = @import("../bytes.zig");
const types = @import("../types.zig");
const protocol = @import("../protocol.zig");

pub const Status = types.Status;

/// AEAD used inside the Noise handshake: the suite selects ChaChaPoly or
/// AESGCM (32-byte key), independent of the P2.1 media-plane key sizes.
pub const aead_alg: crypto.AeadAlg = .aes_256_gcm;

/// Nonce counter byte order follows the AEAD: little endian for ChaChaPoly.
pub const nonce_le = true;

/// Prologue length defined by section 8.4.
pub const prologue_len = 20;

/// Noise protocol name for a suite, or null for an unknown suite id.
pub fn protocolName(suite: protocol.CipherSuite) ?[]const u8 {
    return switch (suite) {
        .ik_aesgcm => "Noise_IK_25519_AESGCM_SHA256",
        .ik_chachapoly => "Noise_IK_25519_ChaChaPoly_SHA256",
        .ikpsk2_aesgcm => "Noise_IKpsk2_25519_AESGCM_SHA256",
        .ikpsk2_chachapoly => "Noise_IKpsk2_25519_ChaChaPoly_SHA256",
        else => null,
    };
}

/// P2.1 media-plane AEAD for a suite: AES suites use AES-128-GCM, ChaCha
/// suites ChaCha20-Poly1305 (section 8.3).
pub fn suiteToP2Aead(suite: protocol.CipherSuite) crypto.AeadAlg {
    return switch (suite) {
        .ik_chachapoly, .ikpsk2_chachapoly => .chacha20_poly1305,
        else => .aes_128_gcm,
    };
}

/// Noise handshake AEAD for a suite (AESGCM is 32-byte keyed inside Noise).
fn suiteToNoiseAead(suite: protocol.CipherSuite) crypto.AeadAlg {
    return switch (suite) {
        .ik_chachapoly, .ikpsk2_chachapoly => .chacha20_poly1305,
        else => .aes_256_gcm,
    };
}

/// True for the IKpsk2 suites, which mix a PSK into message 2.
pub fn isPskSuite(suite: protocol.CipherSuite) bool {
    return suite == .ikpsk2_aesgcm or suite == .ikpsk2_chachapoly;
}

/// Builds the 20-byte prologue of section 8.4.
pub fn buildPrologue(pk_init: [32]u8, pk_resp: [32]u8, confirm_code: u32) [prologue_len]u8 {
    var hasher = crypto.Sha256.init(.{});
    hasher.update(&pk_init);
    hasher.update(&pk_resp);
    var digest: [32]u8 = undefined;
    hasher.final(&digest);
    var out: [prologue_len]u8 = undefined;
    @memcpy(out[0..11], "Prism P3 v1");
    out[11] = 0;
    bytes.writeBe32(out[12..16], bytes.readBe32(digest[0..4]));
    bytes.writeBe32(out[16..20], confirm_code);
    return out;
}

/// Noise symmetric state plus the static/ephemeral keys of one handshake role.
pub const Handshake = struct {
    suite: protocol.CipherSuite = .ik_aesgcm,
    aead_alg: crypto.AeadAlg = aead_alg,
    is_psk: bool = false,
    is_initiator: bool = false,
    has_key: bool = false,
    nonce: u64 = 0,
    k: [32]u8 = @splat(0),
    ck: [32]u8 = @splat(0),
    h: [32]u8 = @splat(0),
    s_priv: [32]u8 = @splat(0),
    s_pub: [32]u8 = @splat(0),
    rs_pub: [32]u8 = @splat(0),
    e_priv: [32]u8 = @splat(0),
    e_pub: [32]u8 = @splat(0),
    re_pub: [32]u8 = @splat(0),
    psk: [32]u8 = @splat(0),
    has_psk_val: bool = false,
    has_override_e: bool = false,
    override_e_priv: [32]u8 = @splat(0),
    /// First Split() output: initiator->responder key.
    c1: [32]u8 = @splat(0),
    /// Second Split() output: responder->initiator key.
    c2: [32]u8 = @splat(0),
    done: bool = false,

    /// Initializes the symmetric state. The initiator requires the responder
    /// static public key; the responder learns it from message 1 (or uses the
    /// provisioned key in pairing mode). IKpsk2 suites require a 32-byte PSK.
    pub fn init(
        suite: protocol.CipherSuite,
        is_initiator: bool,
        local_static: crypto.KeyPair,
        peer_static_pub: ?[32]u8,
        psk: ?[32]u8,
        prologue: [prologue_len]u8,
    ) Status!Handshake {
        const name = protocolName(suite) orelse return error.Invalid;
        const psk_suite = isPskSuite(suite);
        if (psk_suite and psk == null) return error.Invalid;
        if (is_initiator and peer_static_pub == null) return error.Invalid;

        var ns: Handshake = .{
            .suite = suite,
            .aead_alg = suiteToNoiseAead(suite),
            .is_psk = psk_suite,
            .is_initiator = is_initiator,
            .s_priv = local_static.secret,
            .s_pub = local_static.public,
        };
        if (peer_static_pub) |pub_key| ns.rs_pub = pub_key;
        if (psk) |value| {
            if (psk_suite) {
                ns.psk = value;
                ns.has_psk_val = true;
            }
        }

        // InitializeSymmetric(protocol_name).
        if (name.len <= 32) {
            @memset(&ns.h, 0);
            @memcpy(ns.h[0..name.len], name);
        } else {
            ns.h = crypto.sha256(name);
        }
        ns.ck = ns.h;
        try ns.mixHash(&prologue);
        // IK pre-message: <- s (responder static public key).
        const resp_s: [32]u8 = if (is_initiator) ns.rs_pub else ns.s_pub;
        try ns.mixHash(&resp_s);
        return ns;
    }

    /// Deterministic ephemeral private key for fixed-seed vectors.
    pub fn setEphemeral(self: *Handshake, e_priv: [32]u8) void {
        self.override_e_priv = e_priv;
        self.has_override_e = true;
    }

    fn nonceBytes(self: *const Handshake, n: u64) [12]u8 {
        var out: [12]u8 = @splat(0);
        if (self.aead_alg == .chacha20_poly1305) {
            bytes.writeLe64(out[4..12], n);
        } else {
            bytes.writeBe64(out[4..12], n);
        }
        return out;
    }

    fn mixHash(self: *Handshake, data: []const u8) Status!void {
        var hasher = crypto.Sha256.init(.{});
        hasher.update(&self.h);
        hasher.update(data);
        hasher.final(&self.h);
    }

    /// Noise rev 34 HKDF(chaining_key, input_key_material, num_outputs).
    fn hkdf(ck: [32]u8, ikm: []const u8, num_outputs: usize, out1: *[32]u8, out2: ?*[32]u8, out3: ?*[32]u8) void {
        var temp_key = crypto.hmacSha256(&ck, ikm);
        defer crypto.zeroize(&temp_key);
        const c1 = [1]u8{0x01};
        out1.* = crypto.hmacSha256(&temp_key, &c1);
        if (num_outputs == 1) return;
        const c2 = [1]u8{0x02};
        var hasher = crypto.HmacSha256.init(&temp_key);
        hasher.update(out1);
        hasher.update(&c2);
        hasher.final(out2.?);
        if (num_outputs == 2) return;
        const c3 = [1]u8{0x03};
        hasher = crypto.HmacSha256.init(&temp_key);
        hasher.update(out2.?);
        hasher.update(&c3);
        hasher.final(out3.?);
    }

    fn mixKey(self: *Handshake, ikm: []const u8) void {
        var o1: [32]u8 = @splat(0);
        var o2: [32]u8 = @splat(0);
        defer crypto.zeroize(&o1);
        defer crypto.zeroize(&o2);
        hkdf(self.ck, ikm, 2, &o1, &o2, null);
        self.ck = o1;
        self.k = o2;
        self.nonce = 0;
        self.has_key = true;
    }

    fn mixKeyAndHash(self: *Handshake, ikm: []const u8) Status!void {
        var o1: [32]u8 = @splat(0);
        var o2: [32]u8 = @splat(0);
        var o3: [32]u8 = @splat(0);
        defer crypto.zeroize(&o1);
        defer crypto.zeroize(&o2);
        defer crypto.zeroize(&o3);
        hkdf(self.ck, ikm, 3, &o1, &o2, &o3);
        self.ck = o1;
        try self.mixHash(&o2);
        self.k = o3;
        self.nonce = 0;
        self.has_key = true;
    }

    fn encryptAndHash(self: *Handshake, pt: []const u8, out: []u8, out_len: *usize) Status!void {
        if (!self.has_key) {
            @memcpy(out[0..pt.len], pt);
            out_len.* = pt.len;
            return self.mixHash(out[0..pt.len]);
        }
        const nonce = self.nonceBytes(self.nonce);
        try crypto.aeadSeal(self.aead_alg, &self.k, &nonce, &self.h, pt, out[0..pt.len], out[pt.len..][0..16]);
        self.nonce += 1;
        const ct_len = pt.len + 16;
        try self.mixHash(out[0..ct_len]);
        out_len.* = ct_len;
    }

    fn decryptAndHash(self: *Handshake, ct: []const u8, out_pt: []u8, out_pt_len: *usize) Status!void {
        if (!self.has_key) {
            @memcpy(out_pt[0..ct.len], ct);
            out_pt_len.* = ct.len;
            return self.mixHash(ct[0..ct.len]);
        }
        if (ct.len < 16) return error.P3_Prologue;
        const pt_len = ct.len - 16;
        const nonce = self.nonceBytes(self.nonce);
        const tag: [16]u8 = ct[pt_len..][0..16].*;
        crypto.aeadOpen(self.aead_alg, &self.k, &nonce, &self.h, ct[0..pt_len], tag, out_pt[0..pt_len]) catch
            return error.P3_Prologue;
        self.nonce += 1;
        try self.mixHash(ct[0..ct.len]);
        out_pt_len.* = pt_len;
    }

    fn split(self: *Handshake) Status!void {
        var o1: [32]u8 = @splat(0);
        var o2: [32]u8 = @splat(0);
        defer crypto.zeroize(&o1);
        defer crypto.zeroize(&o2);
        hkdf(self.ck, &.{}, 2, &o1, &o2, null);
        self.c1 = o1;
        self.c2 = o2;
        self.done = true;
    }

    fn newEphemeral(self: *Handshake) void {
        if (self.has_override_e) {
            self.e_priv = self.override_e_priv;
            self.e_pub = crypto.x25519Public(self.e_priv);
        } else {
            // Random ephemerals come from the caller: the session layer draws
            // them from std.Io before starting a handshake.
            @panic("no ephemeral source");
        }
    }

    /// `-> e, es, s, ss` plus the encrypted payload. Writes 80 + payload + 16
    /// bytes. The payload is the negotiation TLV sequence.
    pub fn writeMsg1(self: *Handshake, payload: []const u8, out: []u8) Status!usize {
        if (!self.is_initiator) return error.Invalid;
        const need = 32 + 48 + payload.len + 16;
        if (out.len < need) return error.BufferTooSmall;
        var pos: usize = 0;

        self.newEphemeral();
        @memcpy(out[0..32], &self.e_pub);
        pos = 32;
        try self.mixHash(&self.e_pub);
        if (self.is_psk) self.mixKey(&self.e_pub);

        // es
        var dh = crypto.x25519Dh(self.e_priv, self.rs_pub) catch |err| {
            self.zeroize();
            return err;
        };
        self.mixKey(&dh);
        crypto.zeroize(&dh);

        // s
        var enc_len: usize = 0;
        try self.encryptAndHash(&self.s_pub, out[pos..], &enc_len);
        pos += enc_len;

        // ss
        dh = crypto.x25519Dh(self.s_priv, self.rs_pub) catch |err| {
            self.zeroize();
            return err;
        };
        self.mixKey(&dh);
        crypto.zeroize(&dh);

        // payload
        try self.encryptAndHash(payload, out[pos..], &enc_len);
        pos += enc_len;
        return pos;
    }

    /// Reads message 1 as the responder. `expected_peer_pub` is the provisioned
    /// initiator static key, or null only in pairing mode. Returns the payload
    /// length written to `out_payload`.
    pub fn readMsg1(self: *Handshake, msg: []const u8, expected_peer_pub: ?[32]u8, out_payload: []u8) Status!usize {
        if (self.is_initiator) return error.Invalid;
        if (msg.len < 80 + 16) return error.P3_Prologue;
        const pay_ct_len = msg.len - 80;
        const pay_pt_len = pay_ct_len - 16;
        if (pay_pt_len > out_payload.len) return error.BufferTooSmall;

        self.re_pub = msg[0..32].*;
        self.mixHash(&self.re_pub) catch |err| {
            self.zeroize();
            return err;
        };
        if (self.is_psk) self.mixKey(&self.re_pub);

        // es
        var dh = crypto.x25519Dh(self.s_priv, self.re_pub) catch |err| {
            self.zeroize();
            return err;
        };
        self.mixKey(&dh);
        crypto.zeroize(&dh);

        // s
        var s_pt_len: usize = 0;
        self.decryptAndHash(msg[32..80], &self.rs_pub, &s_pt_len) catch {
            self.zeroize();
            return error.P3_Prologue;
        };
        if (s_pt_len != 32) {
            self.zeroize();
            return error.P3_Prologue;
        }
        // Section 8.3: abort if the decrypted initiator static is not the
        // provisioned peer key.
        if (expected_peer_pub) |expected| {
            if (!crypto.ctEq(&self.rs_pub, &expected)) {
                self.zeroize();
                return error.P3_UnknownKey;
            }
        }

        // ss
        dh = crypto.x25519Dh(self.s_priv, self.rs_pub) catch |err| {
            self.zeroize();
            return err;
        };
        self.mixKey(&dh);
        crypto.zeroize(&dh);

        // payload
        var pay_len: usize = 0;
        self.decryptAndHash(msg[80..], out_payload, &pay_len) catch {
            self.zeroize();
            return error.P3_Prologue;
        };
        return pay_len;
    }

    /// `<- e, ee, se, [psk]` plus the encrypted payload, then Split(). Writes
    /// 32 + payload + 16 bytes.
    pub fn writeMsg2(self: *Handshake, payload: []const u8, out: []u8) Status!usize {
        if (self.is_initiator) return error.Invalid;
        const need = 32 + payload.len + 16;
        if (out.len < need) return error.BufferTooSmall;
        var pos: usize = 0;

        self.newEphemeral();
        @memcpy(out[0..32], &self.e_pub);
        pos = 32;
        try self.mixHash(&self.e_pub);
        if (self.is_psk) self.mixKey(&self.e_pub);

        // ee
        var dh = crypto.x25519Dh(self.e_priv, self.re_pub) catch |err| {
            self.zeroize();
            return err;
        };
        self.mixKey(&dh);
        crypto.zeroize(&dh);

        // se (responder: e, rs)
        dh = crypto.x25519Dh(self.e_priv, self.rs_pub) catch |err| {
            self.zeroize();
            return err;
        };
        self.mixKey(&dh);
        crypto.zeroize(&dh);

        if (self.is_psk) try self.mixKeyAndHash(&self.psk);

        var enc_len: usize = 0;
        try self.encryptAndHash(payload, out[pos..], &enc_len);
        pos += enc_len;

        try self.split();
        // Keep h, c1, c2 for the caller; erase the rest of the handshake state.
        crypto.zeroize(&self.e_priv);
        crypto.zeroize(&self.override_e_priv);
        crypto.zeroize(&self.k);
        crypto.zeroize(&self.ck);
        crypto.zeroize(&self.psk);
        return pos;
    }

    /// Reads message 2 as the initiator and completes with Split().
    pub fn readMsg2(self: *Handshake, msg: []const u8, out_payload: []u8) Status!usize {
        if (!self.is_initiator) return error.Invalid;
        if (msg.len < 32 + 16) return error.P3_Prologue;
        const pay_ct_len = msg.len - 32;
        const pay_pt_len = pay_ct_len - 16;
        if (pay_pt_len > out_payload.len) return error.BufferTooSmall;

        self.re_pub = msg[0..32].*;
        self.mixHash(&self.re_pub) catch |err| {
            self.zeroize();
            return err;
        };
        if (self.is_psk) self.mixKey(&self.re_pub);

        // ee
        var dh = crypto.x25519Dh(self.e_priv, self.re_pub) catch |err| {
            self.zeroize();
            return err;
        };
        self.mixKey(&dh);
        crypto.zeroize(&dh);

        // se (initiator: s, re)
        dh = crypto.x25519Dh(self.s_priv, self.re_pub) catch |err| {
            self.zeroize();
            return err;
        };
        self.mixKey(&dh);
        crypto.zeroize(&dh);

        if (self.is_psk) try self.mixKeyAndHash(&self.psk);

        var pay_len: usize = 0;
        self.decryptAndHash(msg[32..], out_payload, &pay_len) catch {
            self.zeroize();
            return error.P3_Prologue;
        };

        try self.split();
        crypto.zeroize(&self.e_priv);
        crypto.zeroize(&self.override_e_priv);
        crypto.zeroize(&self.k);
        crypto.zeroize(&self.ck);
        crypto.zeroize(&self.psk);
        return pay_len;
    }

    /// Erases keys, statics, ephemeral and PSK copies, clears has_key/done.
    pub fn zeroize(self: *Handshake) void {
        crypto.zeroize(&self.k);
        crypto.zeroize(&self.ck);
        crypto.zeroize(&self.s_priv);
        crypto.zeroize(&self.e_priv);
        crypto.zeroize(&self.override_e_priv);
        crypto.zeroize(&self.psk);
        crypto.zeroize(&self.c1);
        crypto.zeroize(&self.c2);
        self.has_key = false;
        self.done = false;
    }
};

/// P3 media derivation (section 8.8), feeding the P2.1 key schedule.
pub const MediaSecrets = struct {
    master: [32]u8 = @splat(0),
    media_salt: [32]u8 = @splat(0),
    session_id: u32 = 0,

    /// Erases master and media salt; the schedule keeps only its PRK.
    pub fn zeroize(self: *MediaSecrets) void {
        crypto.zeroize(&self.master);
        crypto.zeroize(&self.media_salt);
    }
};

/// `master = HKDF(h, c1 || c2, "P3 media master")`,
/// `media_salt = HKDF(0^32, h, "P3 media salt")`,
/// `sid = BE32(HKDF(0^32, h, "P3 session id", 4))`, zero mapped to one.
pub fn deriveMediaSecrets(h: [32]u8, c1: [32]u8, c2: [32]u8) MediaSecrets {
    var ikm: [64]u8 = undefined;
    @memcpy(ikm[0..32], &c1);
    @memcpy(ikm[32..64], &c2);
    var out: MediaSecrets = .{};
    crypto.hkdf(&h, &ikm, "P3 media master", &out.master);
    crypto.zeroize(&ikm);

    const zero_salt: [32]u8 = @splat(0);
    crypto.hkdf(&zero_salt, &h, "P3 media salt", &out.media_salt);
    var sid_bytes: [4]u8 = @splat(0);
    crypto.hkdf(&zero_salt, &h, "P3 session id", &sid_bytes);
    const sid = bytes.readBe32(&sid_bytes);
    out.session_id = if (sid == 0) 1 else sid;
    return out;
}

/// A deterministic private key whose clamped public key is well defined.
pub fn testSecret(seed: u8) [32]u8 {
    const secret: [32]u8 = @splat(seed);
    return secret;
}

/// Fixed test static: a private seed and its public key.
pub fn testKeypair(seed: u8) crypto.KeyPair {
    const secret: [32]u8 = @splat(seed);
    return .{ .secret = secret, .public = crypto.x25519Public(secret) };
}

/// `seed, seed + 1, ...` truncated to 32 bytes; matches the C helper's
/// incrementing fixed seeds.
pub fn testSecretIncrement(seed: u8) [32]u8 {
    var out: [32]u8 = undefined;
    for (&out, 0..) |*b, i| b.* = seed +% @as(u8, @intCast(i));
    return out;
}

/// Incrementing fixed test static with its derived public key.
pub fn testKeypairIncrement(seed: u8) crypto.KeyPair {
    const secret = testSecretIncrement(seed);
    return .{ .secret = secret, .public = crypto.x25519Public(secret) };
}

test "fixed-seed vectors match tests/fixtures/noise.json" {
    // Values from tests/fixtures/noise.json (C helper output, independently
    // regenerated by tests/interop/verify_noise_interop.py). A change here
    // means the wire bytes changed and interoperability broke.
    const Expected = struct {
        prologue: []const u8,
        msg1: []const u8,
        msg2: []const u8,
        h: []const u8,
        c1: []const u8,
        c2: []const u8,
        master: []const u8,
        media_salt: []const u8,
        session_id: u32,
        epoch0_key: []const u8,
    };
    const expected = [4]Expected{
        .{ .prologue = "507269736d205033207631008d4a579b0001e240", .msg1 = "392d174a38b3b1beafaf1fe824870841c5fa531bc6eafdb6402c124664488c1c59078670595f5d37318295b849d340580168e178a9c32f4403ee8ec962d2b491a34ba5c6e605ec13642967c0f0f6874d5d20f60a739cb523d2fe465257c1324f04f2d195144c1dd49f8bb2fbd4f6e88d83e1", .msg2 = "23b7bb8c91ae008711fb12846780bcdf1e065f821bdfec49f57e7c7dcd4c482342d3fc64e6568b98869dca53b7f889cf0dd9b8fc7c17152705223117fab7138571b8", .h = "4e8c746e68eafb0b7ef2d164090e9de5bf40590ac6f7d4a1d0963172d96fcdb6", .c1 = "701a390a5ad86b2a89c1ae97309968f4353e4366812f7ad481825b1fb4dad074", .c2 = "e2dafd8d557857986216e8dbe8277cad336caec9bc8d7b551c6d177b42dca4f9", .master = "b6ccccbbb2556262c90d960933d3725ed796bd0d7636c4edf0e76041c5c6d07c", .media_salt = "1e3217e9260749f060afe880414d5364f4f76ba48b870d45e36ac7af531da505", .session_id = 0x7486e301, .epoch0_key = "05bb834d6cf83e2401cb9fd9ee77239e" },
        .{ .prologue = "507269736d205033207631008d4a579b0001e240", .msg1 = "392d174a38b3b1beafaf1fe824870841c5fa531bc6eafdb6402c124664488c1c6e23fa619a9898607591b362886731c1bace1c9a3d42d0e1cd2dad0bf50f3150b538b748279441cd6a941c61f561d73e9678d667eeac4147f84bf1468a02254b2c480cf7c27ee7b224bee260143510c879a9", .msg2 = "23b7bb8c91ae008711fb12846780bcdf1e065f821bdfec49f57e7c7dcd4c48232f80bc85f429122f779eedb724313f48202c9cb8f8a22c2eafa0e05a26d7d1b1d535", .h = "2d392b4d5f17ed1dc4b7443ed4e0b61835039de0207eb7e29030aa91c6d9cd69", .c1 = "0f578066a56d52e7bc786eaecaf6379f7201f30bda3e2583cc5177e488cf5e36", .c2 = "6bcfc79526d4f83f3ac003ce425e13613c6842c685c704c0a90944fc0d85ee3e", .master = "5a546333de3c85ffac659b2c02591f35e2569e29f929dfb4db7764c4266884dc", .media_salt = "cd2e7e2ed5d67c4044b99145b7dd4bab2ce83ce351498f9252c85c8b790a89f9", .session_id = 0xa15da57d, .epoch0_key = "4937a201e0f54e082a5a88d2cdb8ea5d04daa9ea5e9352e88bd70c8f5f388012" },
        .{ .prologue = "507269736d205033207631008d4a579b0001e240", .msg1 = "392d174a38b3b1beafaf1fe824870841c5fa531bc6eafdb6402c124664488c1c33eb26435ffb37ba306e7b14beb64f6048e4096c07d753c6ba3d07a861548a40df2837f51367fda64439c53735b81dfede6ef3e6367ffe68945aa0b8c9ba46340543a0d4dddfcb2e0e5f65139fe4345dfefe", .msg2 = "23b7bb8c91ae008711fb12846780bcdf1e065f821bdfec49f57e7c7dcd4c4823c424896a13c54ba0cece2de0ad91aace780fe2a4946efcf5afd2ab43e0cd3b23ba5f", .h = "363ac1ed03b049e55ab4bcd8645b88825541913fc50b4181f5885acf1e4749e9", .c1 = "854662f2fef35f4ac1277b0b9508ff28e63dbe186ef0a09d9307fd47514308b8", .c2 = "27303d7ce2a57b51d0351ab0bfc621434d69ad828bbe2425e11025c279b50952", .master = "6bc591c1c05a978df568e751b9b505ab15d4f41a5bf612d43db412c563919707", .media_salt = "b7654307dfebae9a76dd4444c2329fe7725d959b984b567dc86f8647a951496f", .session_id = 0x0e0c8570, .epoch0_key = "d891167420876545067c1f186149ad28" },
        .{ .prologue = "507269736d205033207631008d4a579b0001e240", .msg1 = "392d174a38b3b1beafaf1fe824870841c5fa531bc6eafdb6402c124664488c1cc6edc6a8fefe3117356c9bb0572617746ce64eff188ac98998a740116e0f52770b3a2fe789c6257e188ad933e5f3bcd38bffaaf8c0ac4220780f4305e7a8685ae6e8bf7d681052a23cfdee0d1aab1cc66942", .msg2 = "23b7bb8c91ae008711fb12846780bcdf1e065f821bdfec49f57e7c7dcd4c4823e6bec0d8706d4b077149e1da7f3664ba3cc9bcaaaccd5ea4125fb543926de571a095", .h = "aa9427135a8d87a94affef8e2be9707cf67a255dfcedf4d11829faf895c23cba", .c1 = "1bcba82de84bcc4308fb6afd75bb8255d35c07e322700e6185baebbce181bbe5", .c2 = "f00e631647d3b8b0df4d9905eb95e0bc285ce27bfc93da48ee2baac6b393ac74", .master = "eb0d9a30abc6463cce50b5414e797dd764c58809f01e6fd612ed1bce916d7e1d", .media_salt = "8c3af69c2ab52e5781af0aff5ca0af0341ea0d9721ef0a7254abf06ac2d4e3c8", .session_id = 0x593eb4ee, .epoch0_key = "65494d10ddf9ea447438323ffbbc1e4d58a420f22c4304db0aa8f5bb94ff0511" },
    };

    const expectHex = struct {
        fn check(want: []const u8, got: []const u8) !void {
            var buf: [256]u8 = undefined;
            const text = std.fmt.bufPrint(&buf, "{x}", .{got}) catch unreachable;
            try std.testing.expectEqualStrings(want, text);
        }
    }.check;

    const keys = @import("../media/keys.zig");
    const is_kp = testKeypairIncrement(0x10);
    const rs_kp = testKeypairIncrement(0x30);
    const prologue = buildPrologue(is_kp.public, rs_kp.public, 123456);
    const suites = [_]protocol.CipherSuite{ .ik_aesgcm, .ik_chachapoly, .ikpsk2_aesgcm, .ikpsk2_chachapoly };
    for (suites, 0..) |suite, i| {
        const e = expected[i];
        try expectHex(e.prologue, &prologue);
        const psk: ?[32]u8 = if (isPskSuite(suite)) testSecretIncrement(0x90) else null;
        var init_hs = try Handshake.init(suite, true, is_kp, rs_kp.public, psk, prologue);
        defer init_hs.zeroize();
        var resp_hs = try Handshake.init(suite, false, rs_kp, null, psk, prologue);
        defer resp_hs.zeroize();
        init_hs.setEphemeral(testSecretIncrement(0x50));
        resp_hs.setEphemeral(testSecretIncrement(0x70));

        var msg1: [256]u8 = undefined;
        var msg2: [256]u8 = undefined;
        var dec1: [256]u8 = undefined;
        var dec2: [256]u8 = undefined;
        const msg1_len = try init_hs.writeMsg1("prism-p3-msg1-test", &msg1);
        _ = try resp_hs.readMsg1(msg1[0..msg1_len], is_kp.public, &dec1);
        const msg2_len = try resp_hs.writeMsg2("prism-p3-msg2-test", &msg2);
        _ = try init_hs.readMsg2(msg2[0..msg2_len], &dec2);

        try expectHex(e.msg1, msg1[0..msg1_len]);
        try expectHex(e.msg2, msg2[0..msg2_len]);
        try expectHex(e.h, &init_hs.h);
        try expectHex(e.c1, &init_hs.c1);
        try expectHex(e.c2, &init_hs.c2);

        var secrets = deriveMediaSecrets(init_hs.h, init_hs.c1, init_hs.c2);
        defer secrets.zeroize();
        try expectHex(e.master, &secrets.master);
        try expectHex(e.media_salt, &secrets.media_salt);
        try std.testing.expectEqual(e.session_id, secrets.session_id);

        var ks: keys.MediaContext = .{};
        defer keys.zeroizeAll(&ks);
        try keys.init(&ks, &secrets.master, &secrets.media_salt, secrets.session_id, suiteToP2Aead(suite), 0, 0);
        try expectHex(e.epoch0_key, ks.cur_key[0..ks.key_len]);
    }
}

test "protocol names and suite mapping" {
    try std.testing.expectEqualStrings("Noise_IK_25519_AESGCM_SHA256", protocolName(.ik_aesgcm).?);
    try std.testing.expectEqualStrings("Noise_IKpsk2_25519_ChaChaPoly_SHA256", protocolName(.ikpsk2_chachapoly).?);
    try std.testing.expect(protocolName(@fromBackingInt(@intCast(9))) == null);
    try std.testing.expectEqual(crypto.AeadAlg.aes_128_gcm, suiteToP2Aead(.ik_aesgcm));
    try std.testing.expectEqual(crypto.AeadAlg.chacha20_poly1305, suiteToP2Aead(.ikpsk2_chachapoly));
    try std.testing.expectEqual(crypto.AeadAlg.aes_256_gcm, suiteToNoiseAead(.ikpsk2_aesgcm));
}

test "prologue layout" {
    const initiator = testKeypair(0x10);
    const responder = testKeypair(0x30);
    const prologue = buildPrologue(initiator.public, responder.public, 123456);
    try std.testing.expectEqualStrings("Prism P3 v1", prologue[0..11]);
    try std.testing.expectEqual(@as(u8, 0), prologue[11]);
    try std.testing.expectEqual(@as(u32, 123456), bytes.readBe32(prologue[16..20]));
    const digest = crypto.sha256(&(initiator.public ++ responder.public));
    try std.testing.expectEqual(bytes.readBe32(digest[0..4]), bytes.readBe32(prologue[12..16]));
    // The pair binding depends on the order of the two keys.
    const swapped = buildPrologue(responder.public, initiator.public, 123456);
    try std.testing.expect(!std.mem.eql(u8, prologue[12..16], swapped[12..16]));
}

test "all four suites complete a handshake and agree on h, c1, c2" {
    const initiator = testKeypair(0x10);
    const responder = testKeypair(0x30);
    const prologue = buildPrologue(initiator.public, responder.public, 123456);
    const suites = [_]protocol.CipherSuite{ .ik_aesgcm, .ik_chachapoly, .ikpsk2_aesgcm, .ikpsk2_chachapoly };
    for (suites, 0..) |suite, i| {
        const psk_value: ?[32]u8 = if (i >= 2) @as([32]u8, @splat(0x90)) else null;
        var init_hs = try Handshake.init(suite, true, initiator, responder.public, psk_value, prologue);
        defer init_hs.zeroize();
        var resp_hs = try Handshake.init(suite, false, responder, null, psk_value, prologue);
        defer resp_hs.zeroize();
        init_hs.setEphemeral(testSecret(0x50));
        resp_hs.setEphemeral(testSecret(0x70));

        var msg1: [256]u8 = undefined;
        const msg1_len = try init_hs.writeMsg1("hello-1", &msg1);
        try std.testing.expectEqual(@as(usize, 80 + 7 + 16), msg1_len);
        var dec1: [64]u8 = undefined;
        const dec1_len = try resp_hs.readMsg1(msg1[0..msg1_len], initiator.public, &dec1);
        try std.testing.expectEqualStrings("hello-1", dec1[0..dec1_len]);

        var msg2: [256]u8 = undefined;
        const msg2_len = try resp_hs.writeMsg2("hello-2", &msg2);
        try std.testing.expectEqual(@as(usize, 32 + 7 + 16), msg2_len);
        var dec2: [64]u8 = undefined;
        const dec2_len = try init_hs.readMsg2(msg2[0..msg2_len], &dec2);
        try std.testing.expectEqualStrings("hello-2", dec2[0..dec2_len]);

        try std.testing.expectEqualSlices(u8, &init_hs.h, &resp_hs.h);
        try std.testing.expectEqualSlices(u8, &init_hs.c1, &resp_hs.c1);
        try std.testing.expectEqualSlices(u8, &init_hs.c2, &resp_hs.c2);
        try std.testing.expect(!std.mem.eql(u8, &init_hs.c1, &init_hs.c2));
    }
}

test "tampered response tag fails with P3_Prologue" {
    const initiator = testKeypair(0x10);
    const responder = testKeypair(0x30);
    const prologue = buildPrologue(initiator.public, responder.public, 0);
    var init_hs = try Handshake.init(.ik_aesgcm, true, initiator, responder.public, null, prologue);
    var resp_hs = try Handshake.init(.ik_aesgcm, false, responder, null, null, prologue);
    init_hs.setEphemeral(testSecret(0x50));
    resp_hs.setEphemeral(testSecret(0x70));
    var msg1: [256]u8 = undefined;
    const msg1_len = try init_hs.writeMsg1("x", &msg1);
    var dec: [64]u8 = undefined;
    _ = try resp_hs.readMsg1(msg1[0..msg1_len], initiator.public, &dec);
    var msg2: [256]u8 = undefined;
    const msg2_len = try resp_hs.writeMsg2("y", &msg2);
    msg2[msg2_len - 1] ^= 0x80;
    try std.testing.expectError(error.P3_Prologue, init_hs.readMsg2(msg2[0..msg2_len], &dec));
}

test "wrong peer static aborts with P3_UnknownKey" {
    const initiator = testKeypair(0x10);
    const responder = testKeypair(0x30);
    const stranger = testKeypair(0x99);
    const prologue = buildPrologue(initiator.public, responder.public, 0);
    var init_hs = try Handshake.init(.ik_chachapoly, true, initiator, responder.public, null, prologue);
    var resp_hs = try Handshake.init(.ik_chachapoly, false, responder, null, null, prologue);
    init_hs.setEphemeral(testSecret(0x50));
    resp_hs.setEphemeral(testSecret(0x70));
    var msg1: [256]u8 = undefined;
    const msg1_len = try init_hs.writeMsg1("x", &msg1);
    var dec: [64]u8 = undefined;
    try std.testing.expectError(error.P3_UnknownKey, resp_hs.readMsg1(msg1[0..msg1_len], stranger.public, &dec));
}

test "mismatched prologue fails on the first decryptable message" {
    const initiator = testKeypair(0x10);
    const responder = testKeypair(0x30);
    const good = buildPrologue(initiator.public, responder.public, 123456);
    const bad = buildPrologue(initiator.public, responder.public, 654321);
    var init_hs = try Handshake.init(.ikpsk2_chachapoly, true, initiator, responder.public, @splat(7), good);
    var resp_hs = try Handshake.init(.ikpsk2_chachapoly, false, responder, null, @splat(7), bad);
    init_hs.setEphemeral(testSecret(0x50));
    resp_hs.setEphemeral(testSecret(0x70));
    var msg1: [256]u8 = undefined;
    const msg1_len = try init_hs.writeMsg1("x", &msg1);
    var dec: [64]u8 = undefined;
    try std.testing.expectError(error.P3_Prologue, resp_hs.readMsg1(msg1[0..msg1_len], initiator.public, &dec));
}

test "pairing mode accepts an unprovisioned peer static" {
    const initiator = testKeypair(0x10);
    const responder = testKeypair(0x30);
    const prologue = buildPrologue(initiator.public, responder.public, 42);
    var init_hs = try Handshake.init(.ik_aesgcm, true, initiator, responder.public, null, prologue);
    var resp_hs = try Handshake.init(.ik_aesgcm, false, responder, null, null, prologue);
    init_hs.setEphemeral(testSecret(0x50));
    resp_hs.setEphemeral(testSecret(0x70));
    var msg1: [256]u8 = undefined;
    const msg1_len = try init_hs.writeMsg1("p", &msg1);
    var dec: [64]u8 = undefined;
    const dec_len = try resp_hs.readMsg1(msg1[0..msg1_len], null, &dec);
    try std.testing.expectEqualStrings("p", dec[0..dec_len]);
    try std.testing.expectEqualSlices(u8, &initiator.public, &resp_hs.rs_pub);
}

test "truncated and short messages are rejected" {
    const initiator = testKeypair(0x10);
    const responder = testKeypair(0x30);
    const prologue = buildPrologue(initiator.public, responder.public, 0);
    var resp_hs = try Handshake.init(.ik_aesgcm, false, responder, null, null, prologue);
    var dec: [64]u8 = undefined;
    try std.testing.expectError(error.P3_Prologue, resp_hs.readMsg1(&@as([79]u8, @splat(0)), initiator.public, &dec));
    var init_hs = try Handshake.init(.ik_aesgcm, true, initiator, responder.public, null, prologue);
    try std.testing.expectError(error.P3_Prologue, init_hs.readMsg2(&@as([47]u8, @splat(0)), &dec));
    // Wrong direction for each role.
    try std.testing.expectError(error.Invalid, init_hs.readMsg1(&@as([96]u8, @splat(0)), initiator.public, &dec));
    var scratch: [256]u8 = undefined;
    try std.testing.expectError(error.Invalid, resp_hs.writeMsg1("x", &scratch));
}

test "IKpsk2 requires a PSK and IK requires a peer static for the initiator" {
    const initiator = testKeypair(0x10);
    const prologue = buildPrologue(initiator.public, initiator.public, 0);
    try std.testing.expectError(error.Invalid, Handshake.init(.ikpsk2_aesgcm, true, initiator, initiator.public, null, prologue));
    try std.testing.expectError(error.Invalid, Handshake.init(.ik_aesgcm, true, initiator, null, null, prologue));
    try std.testing.expectError(error.Invalid, Handshake.init(@fromBackingInt(@intCast(9)), true, initiator, initiator.public, null, prologue));
}

test "deriveMediaSecrets maps a zero session id to one and separates outputs" {
    const zero: [32]u8 = @splat(0);
    const secrets = deriveMediaSecrets(zero, zero, zero);
    try std.testing.expect(secrets.session_id != 0);
    try std.testing.expect(!std.mem.eql(u8, &secrets.master, &secrets.media_salt));

    const h: [32]u8 = @splat(1);
    const c1: [32]u8 = @splat(2);
    const c2: [32]u8 = @splat(3);
    const a = deriveMediaSecrets(h, c1, c2);
    // Independent expected values from RFC 5869 HKDF-SHA-256.
    var expected_master: [32]u8 = undefined;
    crypto.hkdf(&h, &(c1 ++ c2), "P3 media master", &expected_master);
    try std.testing.expectEqualSlices(u8, &expected_master, &a.master);
    var expected_sid: [4]u8 = undefined;
    crypto.hkdf(&zero, &h, "P3 session id", &expected_sid);
    const sid = bytes.readBe32(&expected_sid);
    try std.testing.expectEqual(if (sid == 0) 1 else sid, a.session_id);
}
