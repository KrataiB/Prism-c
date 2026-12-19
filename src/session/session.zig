//! P3 session lifecycle (specification 8.4, 8.5, 8.8, 8.10): configuration
//! validation, handshake orchestration, retransmission, rekey, close and the
//! caller-driven tick state machine.
//!
//! A `Session` is single-thread owned and holds every secret of one session;
//! `zeroize` ends their lifetime. Callers supply monotonic time in
//! nanoseconds and never go backwards. No function performs I/O: randomness
//! for ephemerals comes from the caller's `std.Io`, packets are written to
//! caller buffers. Admission (cookies, rate limiting, duplicate cache) is a
//! separate context shared by responder sessions on the same thread.

const std = @import("std");
const types = @import("../types.zig");
const protocol = @import("../protocol.zig");
const bytes = @import("../bytes.zig");
const crypto = @import("../crypto.zig");
const keys = @import("../media/keys.zig");
const media = @import("../media/wire.zig");
const noise = @import("noise.zig");
const negotiation = @import("negotiation.zig");
const admission = @import("admission.zig");
const control = @import("control.zig");

pub const Status = types.Status;
pub const PeerAddr = types.PeerAddr;
pub const NegParams = negotiation.Params;

/// Normative timers (8.10), re-exported from the admission module where the
/// shared constants live.
pub const init_timeout_ns = admission.init_timeout_ns;
pub const confirm_timeout_ns = admission.confirm_timeout_ns;
pub const idle_keepalive_ns = admission.idle_keepalive_ns;
pub const silence_timeout_ns = admission.silence_timeout_ns;
pub const max_retransmits = admission.max_retransmits;

const initial_retx_ns: u64 = 250 * std.time.ns_per_ms;
const max_retx_ns: u64 = 2 * std.time.ns_per_s;

/// Session states (8.10); the numeric values match the C registry.
pub const State = enum(u8) {
    idle = 0,
    initiating = 1,
    confirming = 2,
    established = 3,
    rekeying = 4,
    closing = 5,
};

/// Everything `create` needs; all pointers are borrowed only for the call and
/// their contents are copied.
pub const Config = struct {
    is_initiator: bool = false,
    suite: protocol.CipherSuite = .ik_aesgcm,
    local_static: crypto.KeyPair,
    peer_static: [32]u8 = @splat(0),
    psk: ?[32]u8 = null,
    local_params: NegParams = .{},
    require_cookie: bool = false,
    pairing_mode: bool = false,
    confirm_code: u32 = 0,
};

/// One P3 session. All fields are private state of this module family; the
/// control plane in `control.zig` operates on the same value.
pub const Session = struct {
    closed: bool = false,
    admission: ?*admission.Admission = null,
    cache_owner_id: u64 = 0,
    state: State = .idle,
    is_initiator: bool = false,
    require_cookie: bool = false,
    pairing_mode: bool = false,
    confirm_code: u32 = 0,
    suite: protocol.CipherSuite = .ik_aesgcm,
    local_static: crypto.KeyPair = .{ .secret = @splat(0), .public = @splat(0) },
    peer_static: [32]u8 = @splat(0),
    has_psk: bool = false,
    psk: [32]u8 = @splat(0),
    local_params: NegParams = .{},
    agreed: NegParams = .{},

    noise: noise.Handshake = .{},
    media_keys: keys.MediaContext = .{},
    has_media_keys: bool = false,
    pending_keys: keys.MediaContext = .{},
    has_pending_keys: bool = false,

    ctrl_seq_tx: u32 = 0,
    fb_seq_tx: u32 = 0,
    state_enter_ns: u64 = 0,
    last_rx_ns: u64 = 0,
    last_tx_ns: u64 = 0,
    last_tick_ns: u64 = 0,
    last_retransmit_ns: u64 = 0,
    retransmit_interval_ns: u64 = 0,
    retransmit_attempts: u32 = 0,
    last_init_pkt: [protocol.hs_max_udp_payload]u8 = @splat(0),
    last_init_len: usize = 0,
    noise_msg1_cache: [protocol.hs_max_udp_payload]u8 = @splat(0),
    noise_msg1_len: usize = 0,
    cookie_sent: bool = false,
    close_sent: bool = false,
    close_received: bool = false,
    rekey_requested: bool = false,
    rekey_request_sent: bool = false,
    last_rekey_request_ns: u64 = 0,

    /// Media keys are usable: not closed, present and the state admits media.
    pub fn mediaReady(s: *const Session) bool {
        return !s.closed and s.has_media_keys and
            (s.state == .established or s.state == .rekeying);
    }

    /// Rejects a clock that went backwards relative to any recorded time.
    pub fn validTime(s: *const Session, now_ns: u64) bool {
        return now_ns >= s.state_enter_ns and now_ns >= s.last_tx_ns and
            now_ns >= s.last_rx_ns and now_ns >= s.last_retransmit_ns and
            now_ns >= s.last_tick_ns;
    }

    pub fn getState(s: *const Session) State {
        return s.state;
    }

    /// Copies the negotiated parameters once media keys are usable.
    pub fn getAgreed(s: *const Session, out: *NegParams) Status!void {
        if (!s.mediaReady()) return error.State;
        out.* = s.agreed;
    }

    /// Borrows the live media key schedule; the caller must not outlive it.
    pub fn getMedia(s: *Session, out: *?*keys.MediaContext) Status!void {
        out.* = null;
        if (!s.mediaReady()) return error.State;
        out.* = &s.media_keys;
    }

    /// Erases handshake state, both key schedules, the static secret and the
    /// PSK, and leaves the session closed in IDLE. Idempotent.
    pub fn zeroize(s: *Session) void {
        s.discardCachedResponse();
        s.cache_owner_id = 0;
        s.admission = null;
        s.noise.zeroize();
        keys.zeroizeAll(&s.media_keys);
        keys.zeroizeAll(&s.pending_keys);
        crypto.zeroize(&s.local_static.secret);
        crypto.zeroize(&s.psk);
        crypto.zeroize(&s.last_init_pkt);
        crypto.zeroize(&s.noise_msg1_cache);
        s.has_media_keys = false;
        s.has_pending_keys = false;
        s.closed = true;
        s.state = .idle;
    }

    fn discardCachedResponse(s: *Session) void {
        if (s.admission) |adm| {
            if (s.cache_owner_id != 0) adm.cache.remove(s.cache_owner_id);
        }
    }

    /// Validates `cfg` and copies it. The new session is open, in IDLE.
    pub fn create(cfg: *const Config) Status!Session {
        const psk_suite = isPskSuite(cfg.suite);
        if (@backingInt(cfg.suite) < @backingInt(protocol.CipherSuite.ik_aesgcm) or
            @backingInt(cfg.suite) > @backingInt(protocol.CipherSuite.ikpsk2_chachapoly) or
            cfg.confirm_code > 999_999 or (!cfg.pairing_mode and cfg.confirm_code != 0))
        {
            return error.Invalid;
        }
        const p = cfg.local_params;
        if (psk_suite != (cfg.psk != null) or
            psk_suite != ((p.flags & protocol.NegFlag.psk_used) != 0) or
            p.version != protocol.p3_version or
            p.role > @backingInt(protocol.Role.bidirectional) or
            p.codec_profiles == 0 or (p.codec_profiles & ~@as(u16, 0x3F)) != 0 or
            p.width == 0 or p.height == 0 or p.fps_num == 0 or p.fps_den == 0 or
            p.pixfmt > @backingInt(protocol.PixelFormat.p210le) or
            p.geometry_id > @backingInt(protocol.GeometryId.t3_t4) or
            p.strip_count == 0 or p.strip_count > protocol.p2_max_strips or
            p.mtu_width < protocol.p2_min_mtu_width or p.mtu_width > protocol.p2_max_mtu_width or
            (p.flags & ~@as(u8, 0x0F)) != 0 or
            (p.capabilities & ~@as(u32, 0x0F)) != 0 or
            (p.strip_count > 16 and (p.capabilities & protocol.Capability.feedback_ext) == 0))
        {
            return error.Invalid;
        }

        var s: Session = .{
            .is_initiator = cfg.is_initiator,
            .suite = cfg.suite,
            .local_static = cfg.local_static,
            .peer_static = cfg.peer_static,
            .has_psk = psk_suite,
            .local_params = cfg.local_params,
            .require_cookie = cfg.require_cookie,
            .pairing_mode = cfg.pairing_mode,
            .confirm_code = cfg.confirm_code,
        };
        if (cfg.psk) |psk| s.psk = psk;
        return s;
    }

    /// Draws a random ephemeral from `io` unless a deterministic one is set
    /// (the C implementation drew from the CSPRNG inside noise_init).
    fn ensureEphemeral(hs: *noise.Handshake, io: std.Io) void {
        if (hs.has_override_e) return;
        var secret: [32]u8 = undefined;
        io.random(&secret);
        hs.setEphemeral(secret);
        crypto.zeroize(&secret);
    }

    fn installDerivedKeys(s: *Session, dst: *keys.MediaContext, now_ns: u64) Status!void {
        var secrets = noise.deriveMediaSecrets(s.noise.h, s.noise.c1, s.noise.c2);
        defer secrets.zeroize();
        const rc = keys.init(dst, &secrets.master, &secrets.media_salt, secrets.session_id, noise.suiteToP2Aead(s.suite), keys.default_grace_ns, now_ns);
        // 8.8: master, salt, c1 and c2 are erased as soon as the schedule exists.
        s.noise.zeroize();
        try rc;
    }

    fn buildHelloInitWithCookie(s: *Session, cookie: ?[protocol.hs_cookie_size]u8, out: []u8) Status!usize {
        var body: [protocol.hs_max_udp_payload]u8 = undefined;
        if (protocol.hs_cookie_size + s.noise_msg1_len > body.len) return error.Invalid;
        @memset(body[0..protocol.hs_cookie_size], 0);
        if (cookie) |c| @memcpy(body[0..protocol.hs_cookie_size], &c);
        @memcpy(body[protocol.hs_cookie_size..][0..s.noise_msg1_len], s.noise_msg1_cache[0..s.noise_msg1_len]);
        const body_len = protocol.hs_cookie_size + s.noise_msg1_len;
        const hs_flags: u8 = if (cookie != null) protocol.hs_flag_cookie_present else 0;
        const len = try control.helloEncode(@backingInt(protocol.HsType.hello_init), hs_flags, body[0..body_len], out);
        @memcpy(s.last_init_pkt[0..len], out[0..len]);
        s.last_init_len = len;
        return len;
    }

    /// Initiator: builds HELLO_INIT and enters INITIATING (or stays REKEYING).
    pub fn start(s: *Session, io: std.Io, now_ns: u64, out_pkt: []u8) Status!usize {
        if (!s.is_initiator) return error.Invalid;
        if (s.closed or (s.state != .idle and s.state != .rekeying)) return error.State;
        if (!s.validTime(now_ns)) return error.Invalid;

        const prologue = noise.buildPrologue(s.local_static.public, s.peer_static, s.confirm_code);
        s.noise = try noise.Handshake.init(s.suite, true, s.local_static, s.peer_static, if (s.has_psk) s.psk else null, prologue);
        ensureEphemeral(&s.noise, io);

        var tlv: [negotiation.max_encoded]u8 = undefined;
        const tlv_len = negotiation.encode(&s.local_params, 0, &tlv) catch |err| {
            s.noise.zeroize();
            return err;
        };
        s.noise_msg1_len = s.noise.writeMsg1(tlv[0..tlv_len], &s.noise_msg1_cache) catch |err| {
            s.noise.zeroize();
            return err;
        };

        const len = s.buildHelloInitWithCookie(null, out_pkt) catch |err| {
            s.noise.zeroize();
            return err;
        };
        if (s.state != .rekeying) s.state = .initiating;
        s.state_enter_ns = now_ns;
        s.last_tx_ns = now_ns;
        s.last_retransmit_ns = now_ns;
        s.retransmit_interval_ns = initial_retx_ns;
        s.retransmit_attempts = 1;
        s.cookie_sent = false;
        return len;
    }

    /// Responder: processes HELLO_INIT. Returns HELLO_RETRY (error.P3_Cookie)
    /// or HELLO_RESP in `out_pkt`.
    pub fn onHelloInit(
        s: *Session,
        io: std.Io,
        pkt: []const u8,
        src: *const PeerAddr,
        adm: *admission.Admission,
        now_ns: u64,
        out_pkt: []u8,
    ) Status!usize {
        if (s.is_initiator or src.ip_len != 4 and src.ip_len != 16) return error.Invalid;
        if (s.closed) return error.State;
        if (!s.validTime(now_ns) or (s.admission != null and s.admission != adm)) return error.Invalid;

        // 8.6: rate-limit handshake processing per source and globally.
        if (!adm.rate.allow(src, now_ns)) return error.P3_Rate;

        const hello = try control.helloDecode(pkt);
        if (hello.hs_type != @backingInt(protocol.HsType.hello_init) or
            hello.body.len < protocol.hs_cookie_size + 32)
        {
            return error.Invalid;
        }
        const cookie = hello.body[0..protocol.hs_cookie_size];
        const msg1 = hello.body[protocol.hs_cookie_size..];

        // Stateless cookie verification before any DH.
        if (s.require_cookie) {
            const e_prefix: [8]u8 = msg1[0..8].*;
            const valid = (hello.hs_flags & protocol.hs_flag_cookie_present) != 0 and
                adm.cookie.verify(io, src, e_prefix, cookie[0..protocol.hs_cookie_size].*, now_ns);
            if (!valid) {
                const new_cookie = adm.cookie.compute(io, src, e_prefix, now_ns);
                _ = try control.helloEncode(@backingInt(protocol.HsType.hello_retry), 0, &new_cookie, out_pkt);
                return error.P3_Cookie;
            }
        }

        // Duplicate HELLO_INIT: replay the cached HELLO_RESP without DH work.
        if (adm.cache.find(src, msg1[0..32].*, now_ns)) |cached| {
            if (s.admission != adm or cached.owner_id != s.cache_owner_id) return error.State;
            if (out_pkt.len < cached.resp_len) return error.BufferTooSmall;
            @memcpy(out_pkt[0..cached.resp_len], cached.resp_pkt[0..cached.resp_len]);
            s.last_tx_ns = now_ns;
            return cached.resp_len;
        }
        if (s.cache_owner_id == 0 and adm.next_owner_id == std.math.maxInt(u64)) return error.State;

        if (!s.validTime(now_ns)) return error.Invalid;
        const prologue = noise.buildPrologue(s.peer_static, s.local_static.public, s.confirm_code);
        s.noise = try noise.Handshake.init(s.suite, false, s.local_static, null, if (s.has_psk) s.psk else null, prologue);
        ensureEphemeral(&s.noise, io);

        var tlv_in: [protocol.hs_max_udp_payload]u8 = undefined;
        const expected_peer: ?[32]u8 = if (s.pairing_mode) null else s.peer_static;
        const tlv_in_len = try s.noise.readMsg1(msg1, expected_peer, &tlv_in);

        const peer_offer = negotiation.decode(tlv_in[0..tlv_in_len]) catch |err| {
            s.noise.zeroize();
            return err;
        };
        const agreed = negotiation.negotiate(&peer_offer, &s.local_params, s.noise.is_psk) catch |err| {
            s.noise.zeroize();
            return err;
        };

        var tlv_out: [negotiation.max_encoded]u8 = undefined;
        const tlv_out_len = negotiation.encode(&agreed, 0, &tlv_out) catch |err| {
            s.noise.zeroize();
            return err;
        };

        var msg2: [protocol.hs_max_udp_payload]u8 = undefined;
        const msg2_len = try s.noise.writeMsg2(tlv_out[0..tlv_out_len], &msg2);

        const len = control.helloEncode(@backingInt(protocol.HsType.hello_resp), 0, msg2[0..msg2_len], out_pkt) catch |err| {
            s.noise.zeroize();
            return err;
        };

        // Rekey: install into pending keys while media keeps flowing.
        if (s.state == .established and s.has_media_keys) {
            try s.installDerivedKeys(&s.pending_keys, now_ns);
            s.has_pending_keys = true;
        } else {
            try s.installDerivedKeys(&s.media_keys, now_ns);
            s.has_media_keys = true;
            s.state = .confirming;
        }
        s.agreed = agreed;
        s.state_enter_ns = now_ns;
        s.last_rx_ns = now_ns;
        s.last_tx_ns = now_ns;

        if (s.cache_owner_id == 0) {
            adm.next_owner_id +%= 1;
            s.cache_owner_id = adm.next_owner_id;
            s.admission = adm;
        }
        const stored = adm.cache.put(src, msg1[0..32].*, out_pkt[0..len], now_ns) orelse return error.State;
        stored.owner_id = s.cache_owner_id;
        return len;
    }

    /// Initiator: handles HELLO_RETRY by retransmitting HELLO_INIT with the
    /// cookie and the unchanged Noise message 1.
    pub fn onHelloRetry(s: *Session, pkt: []const u8, now_ns: u64, out_pkt: []u8) Status!usize {
        if (!s.is_initiator) return error.Invalid;
        if (s.state != .initiating and s.state != .rekeying) return error.State;
        if (!s.validTime(now_ns)) return error.Invalid;
        const hello = try control.helloDecode(pkt);
        if (hello.hs_type != @backingInt(protocol.HsType.hello_retry) or
            hello.body.len != protocol.hs_cookie_size)
        {
            return error.Invalid;
        }
        const len = try s.buildHelloInitWithCookie(hello.body[0..protocol.hs_cookie_size].*, out_pkt);
        s.cookie_sent = true;
        s.last_tx_ns = now_ns;
        s.last_retransmit_ns = now_ns;
        return len;
    }

    /// Initiator: handles HELLO_RESP, derives keys, enters ESTABLISHED and
    /// emits HELLO_CONFIRM (an AEAD-empty KEEPALIVE control at epoch 0).
    pub fn onHelloResp(s: *Session, pkt: []const u8, now_ns: u64, out_confirm: []u8) Status!usize {
        if (!s.is_initiator) return error.Invalid;
        if (out_confirm.len < protocol.p2_header_size + protocol.p2_tag_size + 4) return error.BufferTooSmall;
        if (s.state != .initiating and s.state != .rekeying) return error.State;
        if (!s.validTime(now_ns)) return error.Invalid;

        const hello = try control.helloDecode(pkt);
        if (hello.hs_type != @backingInt(protocol.HsType.hello_resp)) return error.Invalid;

        var tlv_buf: [protocol.hs_max_udp_payload]u8 = undefined;
        const tlv_len = s.noise.readMsg2(hello.body, &tlv_buf) catch |err| {
            if (s.state != .rekeying) s.state = .closing;
            return err;
        };
        const agreed = try negotiation.decode(tlv_buf[0..tlv_len]);

        // 8.7: the responder echoes matching VIDEO_FORMAT and STRIPS.
        const lp = &s.local_params;
        if (agreed.width != lp.width or agreed.height != lp.height or
            agreed.fps_num != lp.fps_num or agreed.fps_den != lp.fps_den or
            agreed.pixfmt != lp.pixfmt or agreed.strip_count != lp.strip_count or
            agreed.geometry_id != lp.geometry_id or
            (agreed.codec_profiles & lp.codec_profiles) == 0)
        {
            s.noise.zeroize();
            return error.P3_Negotiation;
        }

        var new_ks: keys.MediaContext = .{};
        s.installDerivedKeys(&new_ks, now_ns) catch |err| {
            keys.zeroizeAll(&new_ks);
            return err;
        };
        if (s.has_media_keys) keys.zeroizeAll(&s.media_keys);
        s.media_keys = new_ks;
        keys.zeroizeAll(&new_ks);
        s.has_media_keys = true;
        s.agreed = agreed;
        s.ctrl_seq_tx = 0;
        s.state = .established;
        s.state_enter_ns = now_ns;
        s.last_rx_ns = now_ns;
        s.last_tx_ns = now_ns;

        return control.emitControl(s, @backingInt(protocol.CtrlType.keepalive), &.{}, now_ns, out_confirm);
    }

    /// Keeps caller-driven idle timers current after authenticated receipt or
    /// successful transmission.
    pub fn noteActivity(s: *Session, now_ns: u64, received: bool) Status!void {
        if (!s.mediaReady()) return error.State;
        if (!s.validTime(now_ns)) return error.Invalid;
        if (received) {
            s.last_rx_ns = now_ns;
        } else {
            s.last_tx_ns = now_ns;
        }
    }

    /// Initiator: starts a non-disruptive rekey; media continues under the old
    /// keys until the new HELLO_CONFIRM.
    pub fn startRekey(s: *Session, io: std.Io, now_ns: u64, out_pkt: []u8) Status!usize {
        if (!s.is_initiator or s.state != .established) return error.Invalid;
        s.state = .rekeying;
        return s.start(io, now_ns, out_pkt) catch |err| {
            s.state = .established;
            return err;
        };
    }

    /// Builds a best-effort CLOSE, erases keys and leaves the handle in IDLE.
    /// Encoding errors are returned after erasure; a small buffer does not
    /// postpone closing.
    pub fn close(s: *Session, reason: u8, now_ns: u64, out_pkt: ?[]u8) Status!usize {
        if (s.closed) return error.State;
        if (!s.validTime(now_ns)) return error.Invalid;
        var out_len: usize = 0;
        var rc: ?Status = null;
        if (s.has_media_keys) {
            if (out_pkt) |buf| {
                const reason_buf = [1]u8{reason};
                const seq = s.ctrl_seq_tx;
                s.ctrl_seq_tx +%= 1;
                media.encodeControl(@backingInt(protocol.CtrlType.close), 0, &reason_buf, seq, s.agreed.mtu_width, controlTxFlags(s), controlTxDir(s), &s.media_keys, buf, &out_len) catch |err| {
                    rc = err;
                };
                s.close_sent = true;
            }
        }
        s.zeroize();
        if (rc) |err| return err;
        return out_len;
    }

    /// Drives timers: retransmissions, handshake/confirm/silence timeouts,
    /// hourly and packet-budget rotation and full rekey requests. Returns the
    /// length of an optional packet written to `out_pkt`.
    pub fn tick(s: *Session, io: std.Io, now_ns: u64, out_pkt: []u8) Status!usize {
        if (!s.validTime(now_ns)) return error.Invalid;
        if (s.closed) return error.State;

        if (s.state == .initiating or s.state == .rekeying) {
            if (now_ns - s.state_enter_ns >= init_timeout_ns or
                s.retransmit_attempts >= max_retransmits)
            {
                s.noise.zeroize();
                if (s.state == .initiating) {
                    s.zeroize();
                } else {
                    s.state = .established;
                }
                return error.P3_Timeout;
            }
            if (now_ns - s.last_retransmit_ns >= s.retransmit_interval_ns) {
                if (out_pkt.len < s.last_init_len) return error.BufferTooSmall;
                @memcpy(out_pkt[0..s.last_init_len], s.last_init_pkt[0..s.last_init_len]);
                const len = s.last_init_len;
                s.last_retransmit_ns = now_ns;
                s.last_tx_ns = now_ns;
                s.retransmit_attempts += 1;
                s.retransmit_interval_ns = @min(s.retransmit_interval_ns * 2, max_retx_ns);
                s.last_tick_ns = now_ns;
                return len;
            }
            s.last_tick_ns = now_ns;
            return 0;
        }

        if (s.state == .confirming) {
            if (now_ns - s.state_enter_ns >= confirm_timeout_ns) {
                s.zeroize();
                return error.P3_Timeout;
            }
            s.last_tick_ns = now_ns;
            return 0;
        }

        if (s.state == .established) {
            if (s.has_pending_keys and now_ns - s.state_enter_ns >= confirm_timeout_ns) {
                keys.zeroizeAll(&s.pending_keys);
                s.has_pending_keys = false;
                s.discardCachedResponse();
                s.last_tick_ns = now_ns;
                return error.P3_Timeout;
            }
            if (now_ns - s.last_rx_ns >= silence_timeout_ns) {
                s.zeroize();
                return error.P3_Timeout;
            }
            const rotate = keys.needsRotation(&s.media_keys, now_ns, 0);
            const rehandshake = s.media_keys.rehandshake_required or
                now_ns - s.media_keys.session_start_ns >= keys.session_max_ns or
                (rotate and s.media_keys.current_epoch == 15 and s.media_keys.epoch_wraps >= 1);
            s.media_keys.rehandshake_required = s.media_keys.rehandshake_required or rehandshake;
            const request_due = !s.rekey_request_sent or
                now_ns - s.last_rekey_request_ns >= idle_keepalive_ns;
            if (!s.has_pending_keys and
                (s.rekey_requested or (rehandshake and (s.is_initiator or request_due))))
            {
                const rc = if (s.is_initiator)
                    s.startRekey(io, now_ns, out_pkt)
                else
                    control.emitControl(s, @backingInt(protocol.CtrlType.rekey_request), &.{0}, now_ns, out_pkt);
                if (rc) |len| {
                    s.rekey_requested = false;
                    s.rekey_request_sent = true;
                    s.last_rekey_request_ns = now_ns;
                    return len;
                } else |err| {
                    return err;
                }
            }
            if (rotate and !rehandshake and !s.has_pending_keys) {
                return control.rotateEpoch(s, now_ns, out_pkt);
            }
            if (now_ns - s.last_tx_ns >= idle_keepalive_ns and s.has_media_keys) {
                return control.emitControl(s, @backingInt(protocol.CtrlType.keepalive), &.{}, now_ns, out_pkt);
            }
        }
        s.last_tick_ns = now_ns;
        return 0;
    }
};

fn controlTxFlags(s: *const Session) u8 {
    var flags: u8 = protocol.Flags.auth;
    if (s.agreed.flags & protocol.NegFlag.encrypt != 0) flags |= protocol.Flags.encrypted;
    return flags;
}

fn controlTxDir(s: *const Session) u8 {
    return if (s.is_initiator) 0 else 1;
}

fn isPskSuite(suite: protocol.CipherSuite) bool {
    return suite == .ikpsk2_aesgcm or suite == .ikpsk2_chachapoly;
}

// ---------------------------------------------------------------------------
// Tests (ported from tests/unit/test_session_lifecycle.c and
// tests/unit/test_session_api.c)

const testing = std.testing;

const Peers = struct {
    tx: Session = .{},
    rx: Session = .{},
    extra: ?Session = null,
    adm: admission.Admission = undefined,
    addr: PeerAddr = .{ .ip = .{ 127, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0 }, .ip_len = 4, .port = 4000 },
    now: u64 = 1_000_000_000,
    threaded: std.Io.Threaded,

    fn init(now: u64, extra: bool) !Peers {
        var p: Peers = .{ .threaded = .init(testing.allocator, .{}), .now = now };
        p.adm = admission.Admission.create(p.io(), now);
        const a = noise.testKeypairIncrement(0x10);
        const b = noise.testKeypairIncrement(0x30);
        var cfg: Config = .{
            .is_initiator = true,
            .suite = .ik_aesgcm,
            .local_static = a,
            .peer_static = b.public,
            .local_params = defaultParams(@backingInt(protocol.Role.source)),
        };
        p.tx = try Session.create(&cfg);
        cfg.is_initiator = false;
        cfg.local_static = b;
        cfg.peer_static = a.public;
        cfg.local_params = defaultParams(@backingInt(protocol.Role.sink));
        p.rx = try Session.create(&cfg);
        if (extra) p.extra = try Session.create(&cfg);
        return p;
    }

    fn io(p: *Peers) std.Io {
        return p.threaded.io();
    }

    fn deinit(p: *Peers) void {
        p.tx.zeroize();
        p.rx.zeroize();
        if (p.extra) |*e| e.zeroize();
        p.adm.destroy();
        p.threaded.deinit();
    }

    /// Runs the four-message handshake: INIT, INIT->RESP, RESP->CONFIRM,
    /// CONFIRM at the responder.
    fn establish(p: *Peers) !void {
        var a: [512]u8 = undefined;
        var b: [512]u8 = undefined;
        const al = try p.tx.start(p.io(), p.now, &a);
        const bl = try p.rx.onHelloInit(p.io(), a[0..al], &p.addr, &p.adm, p.now, &b);
        const conf = try p.tx.onHelloResp(b[0..bl], p.now, &a);
        _ = try control.onControl(&p.rx, a[0..conf], p.now, &b);
    }
};

fn defaultParams(role: u8) NegParams {
    return .{
        .version = protocol.p3_version,
        .role = role,
        .codec_profiles = 1 << @backingInt(protocol.CodecProfile.raw),
        .width = 1920,
        .height = 1080,
        .fps_num = 60,
        .fps_den = 1,
        .pixfmt = @backingInt(protocol.PixelFormat.yuv422p),
        .strip_count = 9,
        .geometry_id = @backingInt(protocol.GeometryId.standard),
        .mtu_width = protocol.p2_default_mtu_width,
        .pacing_open_mbps = 350,
        .pacing_steady_mbps = 250,
        .flags = protocol.NegFlag.require_auth | protocol.NegFlag.encrypt,
        .capabilities = protocol.Capability.feedback_ext | protocol.Capability.cookie_supported,
    };
}

test "factory validation and preestablishment" {
    const a = noise.testKeypairIncrement(0x10);
    const b = noise.testKeypairIncrement(0x30);
    var cfg: Config = .{
        .is_initiator = true,
        .suite = .ik_aesgcm,
        .local_static = a,
        .peer_static = b.public,
        .local_params = defaultParams(@backingInt(protocol.Role.source)),
    };
    cfg.suite = @fromBackingInt(@intCast(0));
    try testing.expectError(error.Invalid, Session.create(&cfg));
    cfg.suite = .ikpsk2_aesgcm; // PSK suite without a PSK
    try testing.expectError(error.Invalid, Session.create(&cfg));
    cfg.suite = .ik_aesgcm;
    cfg.local_params.fps_den = 0;
    try testing.expectError(error.Invalid, Session.create(&cfg));
    cfg.local_params = defaultParams(@backingInt(protocol.Role.source));
    var s = try Session.create(&cfg);
    defer s.zeroize();
    try testing.expectEqual(State.idle, s.getState());
    var media_out: ?*keys.MediaContext = null;
    try testing.expectError(error.State, s.getMedia(&media_out));
    try testing.expect(media_out == null);
    var agreed: NegParams = .{};
    try testing.expectError(error.State, s.getAgreed(&agreed));
}

test "retransmit capacity and schedule" {
    var p = try Peers.init(1_000_000_000, false);
    defer p.deinit();
    var first: [512]u8 = undefined;
    var out: [512]u8 = undefined;
    try testing.expectError(error.BufferTooSmall, p.tx.start(p.io(), p.now, first[0..0]));
    try testing.expectEqual(State.idle, p.tx.getState());
    const first_len = try p.tx.start(p.io(), p.now, &first);

    try testing.expectEqual(@as(usize, 0), try p.tx.tick(p.io(), p.now + 249_999_999, &out));
    try testing.expectError(error.BufferTooSmall, p.tx.tick(p.io(), p.now + 250_000_000, out[0..1]));
    const elapsed = [_]u64{ 250_000_000, 750_000_000, 1_750_000_000, 3_750_000_000 };
    for (elapsed) |t| {
        const len = try p.tx.tick(p.io(), p.now + t, &out);
        try testing.expectEqual(first_len, len);
        try testing.expectEqualSlices(u8, first[0..first_len], out[0..len]);
    }
}

test "backwards clock and handshake timeout" {
    var p = try Peers.init(1_000_000_000, false);
    defer p.deinit();
    var out: [512]u8 = undefined;
    _ = try p.tx.start(p.io(), p.now, &out);
    try testing.expectError(error.Invalid, p.tx.tick(p.io(), p.now - 1, &out));
    try testing.expectEqual(State.initiating, p.tx.getState());
    try testing.expectError(error.P3_Timeout, p.tx.tick(p.io(), p.now + init_timeout_ns, &out));
    try testing.expectError(error.State, p.tx.start(p.io(), p.now + init_timeout_ns, &out));
}

test "confirm timeout and capacity" {
    var p = try Peers.init(1_000_000_000, false);
    defer p.deinit();
    var a: [512]u8 = undefined;
    var b: [512]u8 = undefined;
    const al = try p.tx.start(p.io(), p.now, &a);
    const bl = try p.rx.onHelloInit(p.io(), a[0..al], &p.addr, &p.adm, p.now, &b);
    try testing.expectError(error.BufferTooSmall, p.tx.onHelloResp(b[0..bl], p.now, a[0..1]));
    try testing.expectEqual(State.initiating, p.tx.getState());
    _ = try p.tx.onHelloResp(b[0..bl], p.now, &a);
    try testing.expectError(error.P3_Timeout, p.rx.tick(p.io(), p.now + confirm_timeout_ns, &b));
    var media_out: ?*keys.MediaContext = null;
    try testing.expectError(error.State, p.rx.getMedia(&media_out));
}

test "keepalive and silence" {
    var p = try Peers.init(1_000_000_000, false);
    defer p.deinit();
    try p.establish();
    var out: [512]u8 = undefined;
    try testing.expectEqual(@as(usize, 0), try p.tx.tick(p.io(), p.now + 999_999_999, &out));
    try testing.expectError(error.BufferTooSmall, p.tx.tick(p.io(), p.now + idle_keepalive_ns, out[0..1]));
    const len = try p.tx.tick(p.io(), p.now + idle_keepalive_ns, &out);
    try testing.expect(len > 0);

    var rm: ?*keys.MediaContext = null;
    try p.rx.getMedia(&rm);
    var body: [1]u8 = undefined;
    var ctype: u8 = 0;
    var body_len: u16 = 0;
    var seq: u32 = 99;
    try media.decodeControl(out[0..len], rm, 0, p.now, true, &ctype, null, &body, &body_len, &seq);
    try testing.expectEqual(@backingInt(protocol.CtrlType.keepalive), ctype);
    try testing.expectEqual(@as(u16, 0), body_len);
    try testing.expectEqual(@as(u32, 1), seq);
    try testing.expectError(error.P3_Timeout, p.tx.tick(p.io(), p.now + silence_timeout_ns, &out));
}

test "control results and rekey request" {
    var p = try Peers.init(1_000_000_000, false);
    defer p.deinit();
    try p.establish();
    var rm: ?*keys.MediaContext = null;
    try p.rx.getMedia(&rm);
    var a: [512]u8 = undefined;
    var b: [512]u8 = undefined;
    const stats: [12]u8 = @splat(0);
    const reason = [1]u8{0};
    var al: usize = 0;

    try media.encodeControl(@backingInt(protocol.CtrlType.stats), 0, &stats, 10, 1390, protocol.Flags.auth, 1, rm, &a, &al);
    try testing.expectError(error.Unsupported, control.onControl(&p.tx, a[0..al], p.now, &b));
    try media.encodeControl(@backingInt(protocol.CtrlType.keepalive), 0, &reason, 11, 1390, protocol.Flags.auth, 1, rm, &a, &al);
    try testing.expectError(error.Invalid, control.onControl(&p.tx, a[0..al], p.now, &b));
    try media.encodeControl(0xFE, 0, &.{}, 12, 1390, protocol.Flags.auth, 1, rm, &a, &al);
    _ = try control.onControl(&p.tx, a[0..al], p.now, &b);
    try media.encodeControl(@backingInt(protocol.CtrlType.rekey_request), 0, &reason, 13, 1390, protocol.Flags.auth, 1, rm, &a, &al);
    _ = try control.onControl(&p.tx, a[0..al], p.now, &b);

    const len = try p.tx.tick(p.io(), p.now, &a);
    try testing.expect(len > 0);
    const hello = try control.helloDecode(a[0..len]);
    try testing.expectEqual(@as(u8, @backingInt(protocol.HsType.hello_init)), hello.hs_type);
    try testing.expectEqual(State.rekeying, p.tx.getState());
}

test "rekey capacity preserves session" {
    var p = try Peers.init(1_000_000_000, false);
    defer p.deinit();
    try p.establish();
    var out: [512]u8 = undefined;
    try testing.expectError(error.BufferTooSmall, p.tx.startRekey(p.io(), p.now, out[0..0]));
    try testing.expectEqual(State.established, p.tx.getState());
    _ = try p.tx.startRekey(p.io(), p.now, &out);
}

test "pending rekey expires without closing media" {
    var p = try Peers.init(1_000_000_000, false);
    defer p.deinit();
    try p.establish();
    var rm: ?*keys.MediaContext = null;
    try p.rx.getMedia(&rm);
    const before = try keys.getInfo(rm.?);

    var a: [512]u8 = undefined;
    var b: [512]u8 = undefined;
    const al = try p.tx.startRekey(p.io(), p.now, &a);
    const bl = try p.rx.onHelloInit(p.io(), a[0..al], &p.addr, &p.adm, p.now, &b);
    const conf = try p.tx.onHelloResp(b[0..bl], p.now, &a);

    p.now += confirm_timeout_ns;
    try testing.expectError(error.P3_Timeout, p.rx.tick(p.io(), p.now, &b));
    const after = try keys.getInfo(rm.?);
    try testing.expectEqual(before.session_id, after.session_id);
    try testing.expectEqual(State.established, p.rx.getState());
    // The expired HELLO_CONFIRM no longer verifies under the surviving keys.
    if (control.onControl(&p.rx, a[0..conf], p.now, &b)) |_| {
        return error.TestUnexpectedResult;
    } else |_| {}
}

test "responder requests original initiator" {
    var p = try Peers.init(1_000_000_000, false);
    defer p.deinit();
    try p.establish();
    var tm: ?*keys.MediaContext = null;
    try p.tx.getMedia(&tm);
    var a: [512]u8 = undefined;
    var b: [512]u8 = undefined;
    var al: usize = 0;
    const reason = [1]u8{0};

    try media.encodeControl(@backingInt(protocol.CtrlType.rekey_request), 0, &reason, 40, 1390, protocol.Flags.auth, 0, tm, &a, &al);
    _ = try control.onControl(&p.rx, a[0..al], p.now, &b);
    const len = try p.rx.tick(p.io(), p.now, &a);
    try testing.expect(len > 0);
    var ctype: u8 = 0;
    var decoded: [1]u8 = undefined;
    try media.decodeControl(a[0..len], tm, 1, p.now, true, &ctype, null, &decoded, null, null);
    try testing.expectEqual(@backingInt(protocol.CtrlType.rekey_request), ctype);
    _ = try control.onControl(&p.tx, a[0..len], p.now, &b);
    _ = try p.tx.tick(p.io(), p.now, &a);
    try testing.expectEqual(State.rekeying, p.tx.getState());
}

test "media confirmation and activity" {
    var p = try Peers.init(1_000_000_000, false);
    defer p.deinit();
    var a: [512]u8 = undefined;
    var b: [512]u8 = undefined;
    const al = try p.tx.start(p.io(), p.now, &a);
    const bl = try p.rx.onHelloInit(p.io(), a[0..al], &p.addr, &p.adm, p.now, &b);
    _ = try p.tx.onHelloResp(b[0..bl], p.now, &a);

    // Drop HELLO_CONFIRM; a valid first media packet confirms the responder.
    var tm: ?*keys.MediaContext = null;
    try p.tx.getMedia(&tm);
    const sample = [1]u8{42};
    const hdr: media.Header = .{
        .msg_type = @backingInt(protocol.MsgType.data),
        .flags = protocol.Flags.auth,
        .mtu_width = 256,
        .strip_size = 1,
    };
    var packet: [512]u8 = undefined;
    var packet_len: usize = 0;
    try media.sealPacket(&hdr, tm, 0, &sample, &packet, &packet_len);
    try control.onMedia(&p.rx, packet[0..packet_len], p.now);
    try testing.expectEqual(State.established, p.rx.getState());

    p.now += 4_000_000_000;
    try p.rx.noteActivity(p.now, true);
    try p.tx.noteActivity(p.now, false);
    _ = try p.rx.tick(p.io(), p.now + 4_000_000_000, &b);
    try testing.expectError(error.Invalid, p.rx.noteActivity(p.now - 1, true));
    _ = try p.rx.close(0, p.now + 4_000_000_000, &b);
    try testing.expectError(error.State, p.rx.noteActivity(p.now + 4_000_000_000, true));
}

test "close reply failure is reported" {
    var p = try Peers.init(1_000_000_000, false);
    defer p.deinit();
    try p.establish();
    var close_pkt: [512]u8 = undefined;
    var reply: [512]u8 = undefined;
    const close_len = try p.tx.close(0, p.now, &close_pkt);
    try testing.expectError(error.BufferTooSmall, control.onControl(&p.rx, close_pkt[0..close_len], p.now, reply[0..1]));
    try testing.expectEqual(State.idle, p.rx.getState());
    try testing.expectError(error.State, keys.getInfo(&p.rx.media_keys));
    try testing.expectError(error.State, control.onControl(&p.rx, close_pkt[0..close_len], p.now, &reply));
}

test "time after quiet tick" {
    var p = try Peers.init(1_000_000_000, false);
    defer p.deinit();
    try p.establish();
    var packet: [512]u8 = undefined;
    var out: [512]u8 = undefined;
    var rm: ?*keys.MediaContext = null;
    try p.rx.getMedia(&rm);
    var len: usize = 0;
    try media.encodeControl(@backingInt(protocol.CtrlType.keepalive), 0, &.{}, 1, 1390, protocol.Flags.auth, 1, rm, &packet, &len);

    try testing.expectEqual(@as(usize, 0), try p.tx.tick(p.io(), p.now + 100, &out));
    try testing.expectError(error.Invalid, p.tx.tick(p.io(), p.now + 99, &out));
    try testing.expectError(error.Invalid, p.tx.noteActivity(p.now, true));
    try testing.expectError(error.Invalid, control.onControl(&p.tx, packet[0..len], p.now, &out));
    try testing.expectError(error.Invalid, p.tx.startRekey(p.io(), p.now, &out));
    try testing.expectEqual(State.established, p.tx.getState());
    _ = try control.onControl(&p.tx, packet[0..len], p.now + 100, &out);
}

test "cache requires owning session" {
    var p = try Peers.init(1_000_000_000, true);
    defer p.deinit();
    var other = &p.extra.?;

    var init_pkt: [512]u8 = undefined;
    var response: [512]u8 = undefined;
    var retry: [512]u8 = undefined;
    const il = try p.tx.start(p.io(), p.now, &init_pkt);
    const rl = try p.rx.onHelloInit(p.io(), init_pkt[0..il], &p.addr, &p.adm, p.now, &response);
    try testing.expectError(error.State, other.onHelloInit(p.io(), init_pkt[0..il], &p.addr, &p.adm, p.now, &retry));
    try testing.expectError(error.BufferTooSmall, p.rx.onHelloInit(p.io(), init_pkt[0..il], &p.addr, &p.adm, p.now, retry[0..1]));
    const repeat = try p.rx.onHelloInit(p.io(), init_pkt[0..il], &p.addr, &p.adm, p.now, &retry);
    try testing.expectEqual(rl, repeat);
    try testing.expectEqualSlices(u8, response[0..rl], retry[0..repeat]);

    p.rx.zeroize();
    p.rx = p.extra.?;
    p.extra = null;
    const rl2 = try p.rx.onHelloInit(p.io(), init_pkt[0..il], &p.addr, &p.adm, p.now, &response);
    var confirm: [512]u8 = undefined;
    const cl = try p.tx.onHelloResp(response[0..rl2], p.now, &confirm);
    _ = try control.onControl(&p.rx, confirm[0..cl], p.now, &response);
}

test "expired rekey response is not cached" {
    var p = try Peers.init(1_000_000_000, false);
    defer p.deinit();
    try p.establish();
    var init_pkt: [512]u8 = undefined;
    var response: [512]u8 = undefined;
    var confirm: [512]u8 = undefined;
    const il = try p.tx.startRekey(p.io(), p.now, &init_pkt);
    _ = try p.rx.onHelloInit(p.io(), init_pkt[0..il], &p.addr, &p.adm, p.now, &response);
    p.now += confirm_timeout_ns;
    try testing.expectError(error.P3_Timeout, p.rx.tick(p.io(), p.now, &confirm));
    const rl = try p.rx.onHelloInit(p.io(), init_pkt[0..il], &p.addr, &p.adm, p.now, &response);
    const cl = try p.tx.onHelloResp(response[0..rl], p.now, &confirm);
    _ = try control.onControl(&p.rx, confirm[0..cl], p.now, &response);
}

test "tick drives hourly rotation and daily rekey" {
    var p = try Peers.init(1_000_000_000, false);
    defer p.deinit();
    try p.establish();
    var packet: [512]u8 = undefined;
    var reply: [512]u8 = undefined;
    var rm: ?*keys.MediaContext = null;
    try p.rx.getMedia(&rm);

    p.now += std.time.ns_per_hour;
    try p.tx.noteActivity(p.now, true);
    var len = try p.tx.tick(p.io(), p.now, &packet);
    var ctype: u8 = 0;
    var epoch: [1]u8 = undefined;
    try media.decodeControl(packet[0..len], rm, 0, p.now, true, &ctype, null, &epoch, null, null);
    try testing.expectEqual(@backingInt(protocol.CtrlType.epoch_advance), ctype);
    try testing.expectEqual(@as(u8, 1), epoch[0]);
    _ = try control.onControl(&p.rx, packet[0..len], p.now, &reply);

    p.now += 23 * std.time.ns_per_hour;
    try p.tx.noteActivity(p.now, true);
    len = try p.tx.tick(p.io(), p.now, &packet);
    try testing.expectEqual(State.rekeying, p.tx.getState());
    const hello = try control.helloDecode(packet[0..len]);
    try testing.expectEqual(@as(u8, @backingInt(protocol.HsType.hello_init)), hello.hs_type);
}

test "borrowed media lifetime across rekey" {
    var p = try Peers.init(1_000_000_000, false);
    defer p.deinit();
    try p.establish();
    var rm: ?*keys.MediaContext = null;
    var tm: ?*keys.MediaContext = null;
    try p.rx.getMedia(&rm);
    try p.tx.getMedia(&tm);
    const before = try keys.getInfo(rm.?);

    p.now += 1_000_000;
    var a: [512]u8 = undefined;
    var b: [512]u8 = undefined;
    const al = try p.tx.startRekey(p.io(), p.now, &a);
    const bl = try p.rx.onHelloInit(p.io(), a[0..al], &p.addr, &p.adm, p.now, &b);
    const after_init = try keys.getInfo(rm.?);
    try testing.expectEqual(before.session_id, after_init.session_id);
    const conf = try p.tx.onHelloResp(b[0..bl], p.now, &a);
    _ = try control.onControl(&p.rx, a[0..conf], p.now, &b);

    var again: ?*keys.MediaContext = null;
    try p.rx.getMedia(&again);
    try testing.expect(again == rm);
    const after = try keys.getInfo(rm.?);
    try testing.expect(after.session_id != before.session_id);
    try p.tx.getMedia(&again);
    try testing.expect(again == tm);

    // The borrowed handle is the same slot on both sides, now holding the
    // rekeyed schedule.
    try testing.expect((try keys.getInfo(tm.?)).session_id == after.session_id);

    const close_pkt = try p.tx.close(0, p.now, &a);
    _ = try control.onControl(&p.rx, a[0..close_pkt], p.now, &b);
    try testing.expectEqual(State.idle, p.rx.getState());
}

test "cookie retry round trip" {
    var p = try Peers.init(1_000_000_000, false);
    defer p.deinit();
    // Require a cookie at the responder.
    var cfg: Config = .{
        .is_initiator = false,
        .suite = .ik_aesgcm,
        .local_static = noise.testKeypairIncrement(0x30),
        .peer_static = noise.testKeypairIncrement(0x10).public,
        .require_cookie = true,
        .local_params = defaultParams(@backingInt(protocol.Role.sink)),
    };
    var rx = try Session.create(&cfg);
    defer rx.zeroize();

    var a: [512]u8 = undefined;
    var b: [512]u8 = undefined;
    const al = try p.tx.start(p.io(), p.now, &a);
    // No cookie yet: HELLO_RETRY with a fresh cookie.
    try testing.expectError(error.P3_Cookie, rx.onHelloInit(p.io(), a[0..al], &p.addr, &p.adm, p.now, &b));
    const retry_len = 8 + protocol.hs_cookie_size;
    const retry = try control.helloDecode(b[0..retry_len]);
    try testing.expectEqual(@as(u8, @backingInt(protocol.HsType.hello_retry)), retry.hs_type);
    try testing.expectEqual(@as(usize, protocol.hs_cookie_size), retry.body.len);
    // Retransmit with the cookie; the Noise message is unchanged.
    const al2 = try p.tx.onHelloRetry(b[0..retry_len], p.now, &a);
    const bl = try rx.onHelloInit(p.io(), a[0..al2], &p.addr, &p.adm, p.now, &b);
    const hello = try control.helloDecode(b[0..bl]);
    try testing.expectEqual(@as(u8, @backingInt(protocol.HsType.hello_resp)), hello.hs_type);
    _ = try p.tx.onHelloResp(b[0..bl], p.now, &a);
}

test "create rejects foreign session inputs" {
    var base: Config = .{
        .local_static = noise.testKeypairIncrement(0x10),
        .peer_static = noise.testKeypairIncrement(0x30).public,
        .local_params = defaultParams(@backingInt(protocol.Role.source)),
    };
    // confirm_code outside pairing mode must be zero.
    base.confirm_code = 1;
    try testing.expectError(error.Invalid, Session.create(&base));
    base.confirm_code = 0;
    base.pairing_mode = true;
    base.confirm_code = 1_000_000;
    try testing.expectError(error.Invalid, Session.create(&base));
    base.confirm_code = 999_999;
    var s = try Session.create(&base);
    defer s.zeroize();
}

test "pairing mode handshake with a confirm code" {
    var p = try Peers.init(1_000_000_000, false);
    defer p.deinit();
    // Both peers run in pairing mode with the same six-digit code; the
    // prologue binds it, so a different code fails the first decryptable
    // message.
    const code: u32 = 123456;
    var tx_cfg: Config = .{
        .is_initiator = true,
        .suite = .ik_aesgcm,
        .local_static = noise.testKeypairIncrement(0x10),
        .peer_static = noise.testKeypairIncrement(0x30).public,
        .pairing_mode = true,
        .confirm_code = code,
        .local_params = defaultParams(@backingInt(protocol.Role.source)),
    };
    var tx = try Session.create(&tx_cfg);
    defer tx.zeroize();
    var rx_cfg = tx_cfg;
    rx_cfg.is_initiator = false;
    rx_cfg.local_static = noise.testKeypairIncrement(0x30);
    rx_cfg.peer_static = noise.testKeypairIncrement(0x10).public;
    rx_cfg.confirm_code = (code + 1) % 1_000_000;
    rx_cfg.local_params = defaultParams(@backingInt(protocol.Role.sink));
    var rx = try Session.create(&rx_cfg);
    defer rx.zeroize();

    var a: [512]u8 = undefined;
    var b: [512]u8 = undefined;
    const al = try tx.start(p.io(), p.now, &a);
    try testing.expectError(error.P3_Prologue, rx.onHelloInit(p.io(), a[0..al], &p.addr, &p.adm, p.now, &b));
    // The cache kept no entry for the failed handshake; retry with the right code.
    rx_cfg.confirm_code = code;
    var rx2 = try Session.create(&rx_cfg);
    defer rx2.zeroize();
    const bl = try rx2.onHelloInit(p.io(), a[0..al], &p.addr, &p.adm, p.now, &b);
    _ = try tx.onHelloResp(b[0..bl], p.now, &a);
}
