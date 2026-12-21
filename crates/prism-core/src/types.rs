//! Shared value types: status/error registry, peer address, modular frame
//! comparison (specification sections 3.4 and 10.1).

use core::error::Error as CoreError;
use core::fmt;
use core::net::{IpAddr, SocketAddr};

/// Status and error code registry (spec 10.1, 13.8).
///
/// [`Status::P2Old`], [`Status::P2Dup`] and [`Status::P2Stale`] have wire
/// semantic 0 but are distinct outcomes for the receiver, so they keep
/// distinct tags.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    P2Old,
    P2Dup,
    P2Stale,
    P2Session,
    P2Auth,
    P3Version,
    P3Prologue,
    P3UnknownKey,
    P3Negotiation,
    P3Cookie,
    P3Timeout,
    P3Rate,
    Invalid,
    BufferTooSmall,
    Crypto,
    Io,
    OutOfMemory,
    State,
    Unsupported,
    /// A datagram exceeded the path MTU with fragmentation prevented
    /// (specification 7.5): the OS refused the send (`EMSGSIZE`) instead of
    /// fragmenting. Distinct from [`Status::Io`] so callers can shrink the
    /// negotiated width or start MTU discovery instead of treating it as a
    /// generic transport failure.
    MessageTooLarge,
}

impl Status {
    /// Numeric wire value for a status, matching the specification registry.
    #[must_use]
    pub const fn code(self) -> i32 {
        match self {
            Self::P2Old | Self::P2Dup | Self::P2Stale => 0,
            Self::P2Session => -1,
            Self::P2Auth => -2,
            Self::P3Version => -20,
            Self::P3Prologue => -21,
            Self::P3UnknownKey => -22,
            Self::P3Negotiation => -23,
            Self::P3Cookie => -24,
            Self::P3Timeout => -25,
            Self::P3Rate => -26,
            Self::Invalid => -100,
            Self::BufferTooSmall => -101,
            Self::Crypto => -102,
            Self::Io => -103,
            Self::OutOfMemory => -104,
            Self::State => -105,
            Self::Unsupported => -106,
            Self::MessageTooLarge => -107,
        }
    }
}

impl fmt::Display for Status {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::P2Old => "P2_OK_OLD",
            Self::P2Dup => "P2_OK_DUP",
            Self::P2Stale => "P2_OK_STALE",
            Self::P2Session => "P2_ERR_SESSION",
            Self::P2Auth => "P2_ERR_AUTH",
            Self::P3Version => "P3_ERR_VERSION",
            Self::P3Prologue => "P3_ERR_PROLOGUE",
            Self::P3UnknownKey => "P3_ERR_UNKNOWN_KEY",
            Self::P3Negotiation => "P3_ERR_NEGOTIATION",
            Self::P3Cookie => "P3_ERR_COOKIE",
            Self::P3Timeout => "P3_ERR_TIMEOUT",
            Self::P3Rate => "P3_ERR_RATE",
            Self::Invalid => "ERR_INVALID",
            Self::BufferTooSmall => "ERR_BUFFER_TOO_SMALL",
            Self::Crypto => "ERR_CRYPTO",
            Self::Io => "ERR_IO",
            Self::OutOfMemory => "ERR_OUT_OF_MEMORY",
            Self::State => "ERR_STATE",
            Self::Unsupported => "ERR_UNSUPPORTED",
            Self::MessageTooLarge => "ERR_MESSAGE_TOO_LARGE",
        })
    }
}

impl CoreError for Status {}

/// Crate-wide error: a protocol [`Status`] or an OS I/O error.
///
/// Every layer returns this type so callers handle one enum. Allocation
/// failures use `Error::Status(Status::OutOfMemory)` (no duplicate variant).
#[derive(Debug)]
pub enum Error {
    Status(Status),
    Io(std::io::Error),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Status(s) => s.fmt(f),
            Self::Io(e) => write!(f, "ERR_IO: {e}"),
        }
    }
}

impl CoreError for Error {
    fn source(&self) -> Option<&(dyn CoreError + 'static)> {
        match self {
            Self::Status(s) => Some(s),
            Self::Io(e) => Some(e),
        }
    }
}

impl From<Status> for Error {
    fn from(s: Status) -> Self {
        Self::Status(s)
    }
}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

impl PartialEq for Error {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Status(a), Self::Status(b)) => a == b,
            (Self::Io(a), Self::Io(b)) => a.kind() == b.kind(),
            _ => false,
        }
    }
}

/// Result alias for the crate-wide [`Error`].
pub type Result<T> = core::result::Result<T, Error>;

/// Validated binary IPv4 or IPv6 address (makes invalid lengths unrepresentable).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PeerIp {
    V4([u8; 4]),
    V6([u8; 16]),
}

impl Default for PeerIp {
    fn default() -> Self {
        Self::V4([0; 4])
    }
}

impl PeerIp {
    #[must_use]
    pub const fn as_bytes(&self) -> &[u8] {
        match self {
            Self::V4(octets) => octets,
            Self::V6(octets) => octets,
        }
    }
}

/// Binary IPv4/IPv6 peer endpoint; `port` is host order.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PeerAddr {
    pub ip: PeerIp,
    pub port: u16,
}

impl PeerAddr {
    #[must_use]
    pub const fn v4(ip: [u8; 4], port: u16) -> Self {
        Self {
            ip: PeerIp::V4(ip),
            port,
        }
    }

    #[must_use]
    pub const fn v6(ip: [u8; 16], port: u16) -> Self {
        Self {
            ip: PeerIp::V6(ip),
            port,
        }
    }

    #[must_use]
    pub const fn ip_slice(&self) -> &[u8] {
        self.ip.as_bytes()
    }

    #[must_use]
    pub fn same_ip(&self, other: &Self) -> bool {
        self.ip == other.ip
    }
}

impl From<SocketAddr> for PeerAddr {
    fn from(addr: SocketAddr) -> Self {
        let ip = match addr.ip() {
            IpAddr::V4(a) => PeerIp::V4(a.octets()),
            IpAddr::V6(a) => PeerIp::V6(a.octets()),
        };
        Self {
            ip,
            port: addr.port(),
        }
    }
}

/// Specification 3.4 modular comparison: positive when `a` is newer than `b`.
#[must_use]
pub const fn frame_diff(a: u32, b: u32) -> i32 {
    a.wrapping_sub(b).cast_signed()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_diff_wraps_like_signed_32_bit_subtraction() {
        assert_eq!(1, frame_diff(1, 0));
        assert_eq!(1, frame_diff(0, 0xFFFF_FFFF));
        assert_eq!(-1, frame_diff(0xFFFF_FFFF, 0));
        assert_eq!(0, frame_diff(7, 7));
    }

    #[test]
    fn status_code_matches_the_wire_registry() {
        assert_eq!(0, Status::P2Old.code());
        assert_eq!(-2, Status::P2Auth.code());
        assert_eq!(-24, Status::P3Cookie.code());
        assert_eq!(-106, Status::Unsupported.code());
        assert_eq!(-107, Status::MessageTooLarge.code());
        assert_eq!("ERR_MESSAGE_TOO_LARGE", Status::MessageTooLarge.to_string());
    }

    #[test]
    fn peer_addr_distinguishes_address_families() {
        let v4 = PeerAddr::v4([10, 1, 2, 3], 7);
        let mut v6_bytes = [0u8; 16];
        v6_bytes[..4].copy_from_slice(&[10, 1, 2, 3]);
        let v6 = PeerAddr::v6(v6_bytes, 7);
        assert_ne!(v4, v6);
        assert!(!v4.same_ip(&v6));
        assert_eq!(4, v4.ip_slice().len());
        assert_eq!(16, v6.ip_slice().len());
    }
}
