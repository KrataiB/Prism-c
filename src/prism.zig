//! Prism protocol reference implementation (Zig).
//!
//! Public facade. Import this module to reach the supported API; internal
//! modules (wire helpers, receiver state, key schedules) are not re-exported
//! here.
//!
//! Layer direction: types/protocol/bytes -> crypto -> p1, codec, pacing ->
//! media -> session -> platform. Lower layers never import higher ones.

pub const types = @import("types.zig");
pub const protocol = @import("protocol.zig");
pub const bytes = @import("bytes.zig");
pub const crypto = @import("crypto.zig");

pub const p1 = struct {
    pub const wire = @import("p1/wire.zig");
    pub const receiver = @import("p1/receiver.zig");
};

pub const codec = struct {
    pub const geometry = @import("codec/geometry.zig");
    pub const lossless = @import("codec/lossless.zig");
};

pub const pacing = struct {
    pub const pacer = @import("pacing/pacer.zig");
};

pub const media = struct {
    pub const wire = @import("media/wire.zig");
    pub const keys = @import("media/keys.zig");
    pub const receiver = @import("media/receiver.zig");
    pub const sender = @import("media/sender.zig");
    pub const audio = @import("media/audio.zig");
};

pub const session = struct {
    pub const identity = @import("session/identity.zig");
    pub const pairing = @import("session/pairing.zig");
    pub const noise = @import("session/noise.zig");
    pub const negotiation = @import("session/negotiation.zig");
    pub const admission = @import("session/admission.zig");
    pub const control = @import("session/control.zig");
    pub const session_mod = @import("session/session.zig");
};

test {
    // refAllDecls is shallow: it reaches each layer module but not the nested
    // namespace structs, so each layer root is referenced explicitly here.
    @import("std").testing.refAllDecls(@This());
    _ = p1.wire;
    _ = p1.receiver;
    _ = codec.geometry;
    _ = codec.lossless;
    _ = pacing.pacer;
    _ = media.wire;
    _ = media.keys;
    _ = media.receiver;
    _ = media.sender;
    _ = media.audio;
    _ = session.identity;
    _ = session.pairing;
    _ = session.noise;
    _ = session.negotiation;
    _ = session.admission;
    _ = session.control;
    _ = session.session_mod;
}
