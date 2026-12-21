//! Error types exposed by [`crate`].

use core::error::Error as CoreError;
use core::fmt;

use prism::types::{Error as PrismError, Status};

/// Errors returned by high-level Prism SDK operations.
#[derive(Debug)]
pub enum SdkError {
    /// Error from the underlying Prism protocol or platform adapter.
    Protocol(Status),
    /// Invalid configuration or frame dimension supplied by the caller.
    InvalidConfig(&'static str),
    /// Codec encode or decode failure.
    Codec(String),
    /// Unexpected handshake message or timeout during connection setup.
    Handshake(&'static str),
    /// Received datagram exceeded the receive buffer.
    TruncatedDatagram { full_len: usize },
    /// Session was closed before completing the requested operation.
    Closed,
}

impl fmt::Display for SdkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Protocol(status) => write!(f, "prism protocol error: {status}"),
            Self::InvalidConfig(msg) => write!(f, "invalid configuration: {msg}"),
            Self::Codec(msg) => write!(f, "codec error: {msg}"),
            Self::Handshake(msg) => write!(f, "handshake error: {msg}"),
            Self::TruncatedDatagram { full_len } => {
                write!(f, "truncated UDP datagram ({full_len} bytes)")
            }
            Self::Closed => f.write_str("session closed"),
        }
    }
}

impl CoreError for SdkError {}

impl From<Status> for SdkError {
    fn from(status: Status) -> Self {
        Self::Protocol(status)
    }
}

impl From<PrismError> for SdkError {
    fn from(err: PrismError) -> Self {
        match err {
            PrismError::Status(status) => Self::Protocol(status),
            PrismError::Io(_) => Self::Protocol(Status::Io),
        }
    }
}

/// Result alias for SDK calls.
pub type Result<T> = core::result::Result<T, SdkError>;

pub(crate) fn check_handshake_cancelled(
    cancelled: Option<&std::sync::atomic::AtomicBool>,
) -> Result<()> {
    if cancelled.is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Relaxed)) {
        return Err(SdkError::Handshake("handshake interrupted"));
    }
    Ok(())
}
