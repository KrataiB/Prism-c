//! Caller-driven recovery and admission on a managed video LAN.
use crate::{Result, SdkError, StreamConfig};
use prism::types::Status;
use std::time::Duration;

/// Even per-session pacing ceiling in decimal Mbps, leaving 20% for
/// Ethernet overhead, control traffic and other applications.
///
/// # Errors
/// Rejects zero or unsatisfiable allocations.
pub fn stream_budget_mbps(link_mbps: u32, streams: u32) -> Result<u32> {
    let share = (u64::from(link_mbps) * 4 / 5)
        .checked_div(u64::from(streams))
        .unwrap_or(0);
    if share == 0 {
        return Err(SdkError::InvalidConfig("insufficient link capacity"));
    }
    Ok(share.min(u64::from(u16::MAX)) as u32)
}

/// Run a session or connection attempt again after a transient failure.
/// The factory reloads the same identity and verified peer. Drop the old
/// endpoint in the operation before retrying. Reapply settings on each attempt.
/// This blocks the calling thread, including handshake time and backoff.
///
/// # Errors
/// Returns the final failure. Never retries authentication or configuration
/// failures. A changed identity, peer or cipher suite aborts recovery.
pub fn reconnect<T>(
    attempts: u8,
    mut config: impl FnMut() -> Result<StreamConfig>,
    mut run: impl FnMut(StreamConfig) -> Result<T>,
) -> Result<T> {
    let mut pin = None;
    let mut width = u16::MAX;
    for attempt in 0..attempts {
        let mut cfg = config()?;
        let current = (
            cfg.local_identity.public_key(),
            cfg.peer_public_key,
            cfg.suite,
        );
        if pin.is_some_and(|old| old != current) {
            return Err(SdkError::InvalidConfig(
                "reconnect identity or suite changed",
            ));
        }
        pin = Some(current);
        cfg.mtu_width = cfg.mtu_width.min(width);
        let used = cfg.mtu_width;
        match run(cfg) {
            Err(e) if attempt + 1 == attempts => return Err(e),
            Err(SdkError::Protocol(Status::MessageTooLarge)) if used > 1192 => width = 1192,
            Err(
                SdkError::Closed
                | SdkError::Protocol(Status::P3Timeout | Status::Io)
                | SdkError::Handshake(
                    "handshake timed out"
                    | "receiver handshake timed out"
                    | "receiver confirm timed out",
                ),
            ) => {}
            other => return other,
        }
        std::thread::sleep(Duration::from_millis(50 << attempt.min(4)));
    }
    Err(SdkError::InvalidConfig("no recovery attempts requested"))
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn allocations_are_bounded() {
        assert_eq!(stream_budget_mbps(1000, 4).unwrap(), 200);
        assert!(stream_budget_mbps(1, 4).is_err());
        assert!(stream_budget_mbps(1000, 0).is_err());
    }
    #[test]
    fn retries_stop_when_a_peer_changes() {
        let mut peer = 0_u8;
        let mut runs = 0;
        let result = reconnect(
            3,
            || {
                peer += 1;
                Ok(StreamConfig::default_1080p60(
                    "127.0.0.1:0".parse().unwrap(),
                    crate::KeyIdentity::from_secret_bytes([8; 32]),
                    [peer; 32],
                    crate::CodecKind::Lossless,
                ))
            },
            |_| {
                runs += 1;
                Err::<(), _>(SdkError::Closed)
            },
        );
        assert!(matches!(result, Err(SdkError::InvalidConfig(_))));
        assert_eq!(runs, 1);
    }

    #[test]
    fn retries_preserve_identity_and_reduce_mtu() {
        let mut tries = 0;
        let result = reconnect(
            3,
            || {
                Ok(StreamConfig::default_1080p60(
                    "127.0.0.1:0".parse().unwrap(),
                    crate::KeyIdentity::from_secret_bytes([8; 32]),
                    [9; 32],
                    crate::CodecKind::Lossless,
                ))
            },
            |cfg| {
                tries += 1;
                if tries == 1 {
                    return Err(Status::MessageTooLarge.into());
                }
                Ok(cfg.mtu_width)
            },
        )
        .unwrap();
        assert_eq!(result, 1192);
    }
}
