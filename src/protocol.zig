//! Wire protocol registries and constants (specification sections 5-8, 13).
//! Values come from the normative clauses; the C headers were only a porting
//! reference.

pub const default_port: u16 = 5290; // 4.2, 8.11

// P1 (Section 5)
pub const p1_magic = "P1"; // 0x50 0x31
pub const p1_header_size: usize = 12;
pub const p1_max_payload: usize = 1390;
pub const p1_max_packet: usize = 1402; // 12 + 1390
pub const p1_max_strips: u8 = 9;
pub const p1_max_strip_size: u32 = 255 * 1390; // 354,450

// P2.1 (Section 7)
pub const p2_magic = "P2"; // 0x50 0x32
pub const p2_common_size: usize = 4;
pub const p2_header_size: usize = 24;
pub const p2_tag_size: usize = 16;
pub const p2_nonce_size: usize = 12;
pub const p2_min_mtu_width: u16 = 256;
pub const p2_default_mtu_width: u16 = 1390;
pub const p2_max_mtu_width: u16 = 8932;
pub const p2_max_frags: u16 = 2046;
pub const p2_max_strips: u8 = 32;
pub const p2_ring_frames: u8 = 4;
pub const p2_fb_body_size: usize = 16;
pub const p2_fb_ext_body_size: usize = 36;
pub const p2_max_packet: usize = p2_header_size + p2_max_mtu_width + p2_tag_size;

/// Message types (7.1, 13.1).
pub const MsgType = enum(u4) {
    data = 0x1,
    parity = 0x2,
    burst_parity = 0x3, // reserved
    feedback = 0x4,
    hello = 0x5,
    control = 0x6,
    feedback_ext = 0x7,
    audio = 0x8,
    _,

    /// Message type used in the AEAD nonce (7.6). AUDIO uses 0x8, whose low
    /// three bits are 0, a value no other message type uses.
    pub fn nonceType(self: MsgType) u4 {
        return @backingInt(self) & 0x7;
    }
};

/// Flags, low nibble of byte 2 (7.1, 13.3).
pub const Flags = struct {
    pub const idr: u8 = 1 << 0;
    pub const auth: u8 = 1 << 1;
    pub const encrypted: u8 = 1 << 2;
    pub const last_strip: u8 = 1 << 3;
};

/// Codec profile IDs (6.1, 13.2).
pub const CodecProfile = enum(u4) {
    raw = 0x0,
    avc_422 = 0x1,
    hevc_422 = 0x2,
    t4 = 0x3,
    l3 = 0x4,
    l2 = 0x5,
    _,
};

/// Audio codec IDs (7.4).
pub const AudioCodec = enum(u4) {
    lpcm16 = 0,
    opus = 1,
    _,
};

/// fec_hint values (7.3, 13.4).
pub const FecHint = enum(u8) {
    xor = 0,
    burst_interleaved = 1,
    backoff = 2,
    _,
};

/// P3 cipher suites (8.3).
pub const CipherSuite = enum(u8) {
    ik_aesgcm = 0x01,
    ik_chachapoly = 0x02,
    ikpsk2_aesgcm = 0x03,
    ikpsk2_chachapoly = 0x04,
    _,
};

/// P3 handshake message types (8.5, 13.5).
pub const HsType = enum(u8) {
    hello_init = 0x1,
    hello_resp = 0x2,
    hello_retry = 0x3,
    hello_confirm = 0x4,
    _,
};

pub const hs_flag_cookie_present: u8 = 1 << 0;
pub const hs_subheader_size: usize = 4;
pub const hs_cookie_size: usize = 16;
pub const hs_max_datagram_ip: usize = 512;
pub const hs_max_udp_payload: usize = 464; // 512 - 48 (IPv6 + UDP)

/// P3 control types (8.9, 13.6).
pub const CtrlType = enum(u8) {
    keepalive = 0x1,
    mtu_probe = 0x2,
    epoch_advance = 0x3,
    rekey_request = 0x4,
    close = 0x5,
    stats = 0x6,
    _,
};

/// Negotiation TLV types (8.7, 13.7).
pub const TlvType = enum(u8) {
    version = 0x01,
    role = 0x02,
    codec_profiles = 0x03,
    video_format = 0x04,
    strips = 0x05,
    mtu_width = 0x06,
    pacing = 0x07,
    flags = 0x08,
    capabilities = 0x09,
    padding = 0xFF,
    _,
};

pub const p3_version: u16 = 0x0300;

/// ROLE TLV values (8.7).
pub const Role = enum(u8) {
    source = 0,
    sink = 1,
    bidirectional = 2,
    _,
};

/// FLAGS TLV bits (8.7).
pub const NegFlag = struct {
    pub const require_auth: u8 = 1 << 0;
    pub const encrypt: u8 = 1 << 1;
    pub const psk_used: u8 = 1 << 2;
    pub const audio: u8 = 1 << 3;
};

/// CAPABILITIES TLV bits (8.7).
pub const Capability = struct {
    pub const feedback_ext: u32 = 1 << 0;
    pub const audio: u32 = 1 << 1;
    pub const jumbo: u32 = 1 << 2;
    pub const cookie_supported: u32 = 1 << 3;
};

/// Pixel formats in VIDEO_FORMAT (8.7).
pub const PixelFormat = enum(u8) {
    yuv422p = 0,
    p210le = 1,
    _,
};

/// Strip geometry IDs (6.2).
pub const GeometryId = enum(u8) {
    standard = 0, // AVC, L1, L2, L3
    t3_t4 = 1,
    _,
};

test "audio nonce type is unique" {
    const std_mod = @import("std");
    try std_mod.testing.expectEqual(@as(u4, 0), MsgType.audio.nonceType());
    try std_mod.testing.expectEqual(@as(u4, 1), MsgType.data.nonceType());
    try std_mod.testing.expectEqual(@as(u4, 6), MsgType.control.nonceType());
}
