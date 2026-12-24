//! Wire protocol registries and constants (specification sections 5-8, 13).
//! Values come from the normative clauses.

use crate::Status;

pub const DEFAULT_PORT: u16 = 5290; // 4.2, 8.11

// ── P1 (Section 5) ──
pub const P1_MAGIC: [u8; 2] = *b"P1"; // 0x50 0x31
pub const P1_HEADER_SIZE: usize = 12;
pub const P1_MAX_PAYLOAD: usize = 1390;
pub const P1_MAX_PACKET: usize = 1402; // 12 + 1390
pub const P1_MAX_STRIPS: u8 = 9;
pub const P1_MAX_STRIP_SIZE: u32 = 255 * 1390; // 354,450

// ── P2.1 (Section 7) ──
pub const P2_MAGIC: [u8; 2] = *b"P2"; // 0x50 0x32
pub const P2_COMMON_SIZE: usize = 4;
pub const P2_HEADER_SIZE: usize = 24;
pub const P2_TAG_SIZE: usize = 16;
pub const P2_NONCE_SIZE: usize = 12;
pub const P2_MIN_MTU_WIDTH: u16 = 256;
pub const P2_DEFAULT_MTU_WIDTH: u16 = 1390;
pub const P2_MAX_MTU_WIDTH: u16 = 8932;
pub const P2_MAX_FRAGS: u16 = 2046;
pub const P2_MAX_STRIPS: u8 = 32;
pub const P2_RING_FRAMES: u8 = 4;
pub const P2_FB_BODY_SIZE: usize = 16;
pub const P2_FB_EXT_BODY_SIZE: usize = 36;
pub const P2_MAX_BURST_GROUPS: usize = 255;
pub const P2_MAX_PACKET: usize = P2_HEADER_SIZE + P2_MAX_MTU_WIDTH as usize + P2_TAG_SIZE;

/// Generates `const fn from_u8` and `TryFrom<u8, Error = Status>` for wire enums.
macro_rules! wire_enum {
    (
        $(#[$meta:meta])*
        pub enum $name:ident {
            $(
                $(#[$vmeta:meta])*
                $variant:ident = $val:expr
            ),+ $(,)?
        }
    ) => {
        $(#[$meta])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        #[repr(u8)]
        pub enum $name {
            $(
                $(#[$vmeta])*
                $variant = $val,
            )+
        }

        impl $name {
            #[must_use]
            pub const fn from_u8(v: u8) -> Option<Self> {
                match v {
                    $($val => Some(Self::$variant),)+
                    _ => None,
                }
            }
        }

        impl TryFrom<u8> for $name {
            type Error = Status;

            fn try_from(v: u8) -> Result<Self, Self::Error> {
                Self::from_u8(v).ok_or(Status::Invalid)
            }
        }
    };
}

/// Message type code (7.1, 13.1).
///
/// Kept as a raw `u8` newtype: the registry is non-exhaustive on the wire and
/// the nonce uses the raw low three bits of the code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MsgType(pub u8);

impl MsgType {
    pub const DATA: Self = Self(0x1);
    pub const PARITY: Self = Self(0x2);
    pub const BURST_PARITY: Self = Self(0x3); // block/interleaved XOR parity
    pub const FEEDBACK: Self = Self(0x4);
    pub const HELLO: Self = Self(0x5);
    pub const CONTROL: Self = Self(0x6);
    pub const FEEDBACK_EXT: Self = Self(0x7);
    pub const AUDIO: Self = Self(0x8);

    /// Message type used in the AEAD nonce (7.6). AUDIO uses 0x8, whose low
    /// three bits are 0, a value no other message type uses.
    #[must_use]
    pub const fn nonce_type(self) -> u8 {
        self.0 & 0x7
    }
}

/// Flags, low nibble of byte 2 (7.1, 13.3).
pub mod flags {
    pub const IDR: u8 = 1 << 0;
    pub const AUTH: u8 = 1 << 1;
    pub const ENCRYPTED: u8 = 1 << 2;
    pub const LAST_STRIP: u8 = 1 << 3;
}

wire_enum! {
    /// Codec profile IDs (6.1, 13.2).
    pub enum CodecProfile {
        Raw = 0x0,
        Avc422 = 0x1,
        Hevc422 = 0x2,
        Lossless = 0x3,
        Radix10 = 0x4,
        SplitBlocks = 0x5,
        /// Pure-Rust JPEG XS (ISO/IEC 21122) 8-bit 4:2:2 intra strips (extension).
        JpegXs422 = 0x6,
        /// Apple `ProRes` 422 Standard whole-frame access units (extension).
        ProRes422 = 0x7,
    }
}

impl CodecProfile {
    /// Bitmask of all defined codec profile bits (`0..=7`).
    pub const ALL_MASK: u16 = (1 << Self::Raw as u16)
        | (1 << Self::Avc422 as u16)
        | (1 << Self::Hevc422 as u16)
        | (1 << Self::Lossless as u16)
        | (1 << Self::Radix10 as u16)
        | (1 << Self::SplitBlocks as u16)
        | (1 << Self::JpegXs422 as u16)
        | (1 << Self::ProRes422 as u16);
}

wire_enum! {
    /// Group size code packed into bits `10..=9` of `BURST_PARITY` `frag_idx`.
    pub enum BurstGroupSize {
        G4 = 0,
        G8 = 1,
        G16 = 2,
        G32 = 3,
    }
}

impl BurstGroupSize {
    /// Number of data fragments protected by one `BURST_PARITY` packet.
    #[must_use]
    pub const fn count(self) -> u16 {
        match self {
            Self::G4 => 4,
            Self::G8 => 8,
            Self::G16 => 16,
            Self::G32 => 32,
        }
    }
}

wire_enum! {
    /// Audio codec IDs (7.4).
    pub enum AudioCodec {
        Lpcm16 = 0,
        Opus = 1,
    }
}

wire_enum! {
    /// `fec_hint` values (7.3, 13.4).
    pub enum FecHint {
        Xor = 0,
        BurstInterleaved = 1,
        Backoff = 2,
    }
}

wire_enum! {
    /// P3 cipher suites (8.3).
    pub enum CipherSuite {
        IkAesGcm = 0x01,
        IkChaChaPoly = 0x02,
        IkPsk2AesGcm = 0x03,
        IkPsk2ChaChaPoly = 0x04,
    }
}

impl CipherSuite {
    #[must_use]
    pub const fn uses_psk(self) -> bool {
        matches!(self, Self::IkPsk2AesGcm | Self::IkPsk2ChaChaPoly)
    }

    #[must_use]
    pub const fn is_chacha(self) -> bool {
        matches!(self, Self::IkChaChaPoly | Self::IkPsk2ChaChaPoly)
    }
}

wire_enum! {
    /// P3 handshake message types (8.5, 13.5).
    pub enum HsType {
        HelloInit = 0x1,
        HelloResp = 0x2,
        HelloRetry = 0x3,
        HelloConfirm = 0x4,
    }
}

pub const HS_FLAG_COOKIE_PRESENT: u8 = 1 << 0;
pub const HS_SUBHEADER_SIZE: usize = 4;
pub const HS_COOKIE_SIZE: usize = 16;
pub const HS_MAX_DATAGRAM_IP: usize = 512;
pub const HS_MAX_UDP_PAYLOAD: usize = 464; // 512 - 48 (IPv6 + UDP)

wire_enum! {
    /// P3 control types (8.9, 13.6).
    pub enum CtrlType {
        Keepalive = 0x1,
        MtuProbe = 0x2,
        EpochAdvance = 0x3,
        RekeyRequest = 0x4,
        Close = 0x5,
        Stats = 0x6,
        /// Stream metadata payload (extension).
        Metadata = 0x7,
        /// Program/preview tally state update (extension).
        Tally = 0x8,
        /// Correlated MTU probe acknowledgment (extension): body is
        /// `u16 probe_id | u16 probed_width`, echoing the corresponding
        /// [`CtrlType::MtuProbe`] so only the tested size is confirmed.
        MtuProbeAck = 0x9,
    }
}

wire_enum! {
    /// Negotiation TLV types (8.7, 13.7).
    pub enum TlvType {
        Version = 0x01,
        Role = 0x02,
        CodecProfiles = 0x03,
        VideoFormat = 0x04,
        Strips = 0x05,
        MtuWidth = 0x06,
        Pacing = 0x07,
        Flags = 0x08,
        Capabilities = 0x09,
        Padding = 0xFF,
    }
}

pub const P3_VERSION: u16 = 0x0300;

wire_enum! {
    /// ROLE TLV values (8.7).
    #[derive(Default)]
    pub enum Role {
        #[default]
        Source = 0,
        Sink = 1,
        Bidirectional = 2,
    }
}

/// FLAGS TLV bits (8.7).
pub mod neg_flag {
    pub const REQUIRE_AUTH: u8 = 1 << 0;
    pub const ENCRYPT: u8 = 1 << 1;
    pub const PSK_USED: u8 = 1 << 2;
    pub const AUDIO: u8 = 1 << 3;
    pub const ALL_MASK: u8 = REQUIRE_AUTH | ENCRYPT | PSK_USED | AUDIO;
}

/// CAPABILITIES TLV bits (8.7).
pub mod capability {
    pub const FEEDBACK_EXT: u32 = 1 << 0;
    pub const AUDIO: u32 = 1 << 1;
    pub const JUMBO: u32 = 1 << 2;
    pub const COOKIE_SUPPORTED: u32 = 1 << 3;
    /// Both peers can send and receive `BURST_PARITY` (extension).
    pub const BURST_FEC: u32 = 1 << 4;
    /// Both peers understand correlated `MTU_PROBE_ACK` replies (extension).
    pub const MTU_PROBE_ACK: u32 = 1 << 5;
    /// Receiver-initiated streams and authenticated Tally / Metadata v1.
    pub const LIVE_V1: u32 = 1 << 6;
    pub const ALL_MASK: u32 =
        LIVE_V1 | FEEDBACK_EXT | AUDIO | JUMBO | COOKIE_SUPPORTED | BURST_FEC | MTU_PROBE_ACK;
}

wire_enum! {
    /// Pixel formats in `VIDEO_FORMAT` (8.7).
    #[derive(Default)]
    pub enum PixelFormat {
        /// 8-bit planar YCbCr 4:2:2, in Y, Cb, Cr plane order.
        #[default]
        I422 = 0,
        P210Le = 1,
        /// 8-bit biplanar 4:2:0, supported by the native lossless and H.264 profiles.
        Nv12 = 2,
        /// 10-bit bi-planar 4:2:0 (`p010le`, extension for HEVC Main10 paths).
        P010Le = 3,
    }
}

wire_enum! {
    /// Strip geometry IDs (6.2).
    #[derive(Default)]
    pub enum GeometryId {
        /// 1080p table with even row boundaries, including lossless NV12.
        #[default]
        EvenRowBoundaries = 0,
        /// 1080p table with a 24-row final strip.
        ShortTail = 1,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audio_nonce_type_is_unique() {
        assert_eq!(0, MsgType::AUDIO.nonce_type());
        assert_eq!(1, MsgType::DATA.nonce_type());
        assert_eq!(6, MsgType::CONTROL.nonce_type());
    }

    #[test]
    fn wire_enum_try_from_matches_from_u8() {
        assert_eq!(Ok(CipherSuite::IkAesGcm), CipherSuite::try_from(0x01));
        assert_eq!(Err(Status::Invalid), CipherSuite::try_from(0x00));
        assert_eq!(Ok(GeometryId::ShortTail), GeometryId::try_from(1));
        assert_eq!(Err(Status::Invalid), GeometryId::try_from(2));
        assert_eq!(0xFF, CodecProfile::ALL_MASK);
        assert_eq!(Ok(CodecProfile::JpegXs422), CodecProfile::try_from(0x06));
        assert_eq!(Ok(CodecProfile::ProRes422), CodecProfile::try_from(0x07));
        assert_eq!(Ok(PixelFormat::Nv12), PixelFormat::try_from(2));
        assert_eq!(Ok(PixelFormat::P010Le), PixelFormat::try_from(3));
        assert_eq!(Ok(CtrlType::Tally), CtrlType::try_from(0x8));
        assert_eq!(Ok(CtrlType::MtuProbeAck), CtrlType::try_from(0x9));
        assert_eq!(8, BurstGroupSize::G8.count());
        assert_eq!(0x0F, neg_flag::ALL_MASK);
        assert_eq!(0x40, capability::LIVE_V1);
        assert_eq!(0x3F, capability::ALL_MASK & !capability::LIVE_V1);
    }
}
