//! UDP socket adapter: the only place in the workspace that touches sockets.
//!
//! Distinguishes timeouts, empty datagrams, truncated datagrams (`MSG_TRUNC`
//! via `socket2::recv_from_vectored_with_flags` on every platform), successful
//! payloads, and I/O errors, matching `docs/rust-sdk.txt`.

use core::cell::Cell;
use core::mem::MaybeUninit;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::time::Duration;

use prism_core::Status;
use prism_core::types::PeerAddr;

/// Preferred socket queue size for high-rate video (4 MiB).
pub const DEFAULT_RCVBUF_BYTES: usize = 4 * 1024 * 1024;

/// A socket address in protocol-neutral form.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Address(SocketAddr);

impl From<SocketAddr> for Address {
    fn from(addr: SocketAddr) -> Self {
        Self(addr)
    }
}

impl Address {
    /// Parses `ip` as either an IPv4 or IPv6 literal.
    ///
    /// # Errors
    /// [`Status::Invalid`] for a malformed address.
    pub fn parse(ip: &str, port: u16) -> Result<Self, Status> {
        let addr: IpAddr = ip.parse().map_err(|_| Status::Invalid)?;
        Ok(Self(SocketAddr::new(addr, port)))
    }

    /// Parses `ip` as an IPv4 literal.
    ///
    /// # Errors
    /// [`Status::Invalid`] for a malformed address.
    pub fn parse_ipv4(ip: &str, port: u16) -> Result<Self, Status> {
        let v4: Ipv4Addr = ip.parse().map_err(|_| Status::Invalid)?;
        Ok(Self(SocketAddr::new(IpAddr::V4(v4), port)))
    }

    /// Parses `ip` as an IPv6 literal.
    ///
    /// # Errors
    /// [`Status::Invalid`] for a malformed address.
    pub fn parse_ipv6(ip: &str, port: u16) -> Result<Self, Status> {
        let v6: Ipv6Addr = ip.parse().map_err(|_| Status::Invalid)?;
        Ok(Self(SocketAddr::new(IpAddr::V6(v6), port)))
    }

    #[must_use]
    pub const fn port(&self) -> u16 {
        self.0.port()
    }

    #[must_use]
    pub fn peer(&self) -> PeerAddr {
        PeerAddr::from(self.0)
    }
}

/// Distinct outcomes of receiving a UDP datagram.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecvOutcome {
    /// Timeout expired (or no datagram available on a zero-timeout poll).
    Timeout,
    /// A zero-byte datagram was received.
    Empty { from: Address },
    /// The datagram exceeded the caller's buffer. `full_len` equals the full
    /// datagram length when reported by the OS (`MSG_TRUNC` on Linux) or the
    /// buffer length when only truncation flag semantics are available (macOS/BSD).
    Truncated { from: Address, full_len: usize },
    /// A complete non-empty datagram was written into `buf[..len]`.
    Datagram { len: usize, from: Address },
}

const BATCH_SIZE: usize = if cfg!(target_os = "linux") {
    16
} else if cfg!(target_os = "macos") {
    8
} else {
    1
};

/// Caller-owned scratch space for a bounded batch of UDP receives.
/// A payload borrow is valid until the next mutable operation on the batch.
pub struct ReceiveBatch {
    buffers: [Vec<u8>; BATCH_SIZE],
    outcomes: [RecvOutcome; BATCH_SIZE],
    next: usize,
    len: usize,
}

impl ReceiveBatch {
    /// Initializes packet storage for datagrams up to `packet_bytes` bytes.
    ///
    /// # Errors
    /// [`Status::Invalid`] for a zero size or [`Status::OutOfMemory`] on allocation failure.
    pub fn new(packet_bytes: usize) -> Result<Self, Status> {
        if packet_bytes == 0 {
            return Err(Status::Invalid);
        }
        let mut buffers = std::array::from_fn(|_| Vec::new());
        for buffer in &mut buffers {
            buffer
                .try_reserve_exact(packet_bytes)
                .map_err(|_| Status::OutOfMemory)?;
            buffer.resize(packet_bytes, 0);
        }
        Ok(Self {
            buffers,
            outcomes: [RecvOutcome::Timeout; BATCH_SIZE],
            next: 0,
            len: 0,
        })
    }

    /// Returns the next receive outcome without consuming its packet.
    #[must_use]
    pub fn peek(&self) -> Option<RecvOutcome> {
        (self.next < self.len).then(|| self.outcomes[self.next])
    }

    /// Removes the next result and borrows its payload if it was received in full.
    pub fn pop(&mut self) -> Option<(RecvOutcome, &[u8])> {
        let outcome = self.peek()?;
        let buffer = &self.buffers[self.next];
        self.next += 1;
        let len = match outcome {
            RecvOutcome::Datagram { len, .. } => len,
            _ => 0,
        };
        Some((outcome, &buffer[..len]))
    }
}

fn received(from: Address, len: usize, capacity: usize, truncated: bool) -> RecvOutcome {
    if truncated || len > capacity {
        RecvOutcome::Truncated {
            from,
            full_len: len,
        }
    } else if len == 0 {
        RecvOutcome::Empty { from }
    } else {
        RecvOutcome::Datagram { len, from }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WaitMode {
    Unset,
    NonBlocking,
    Blocking,
    TimeoutMs(u32),
}

/// Sets the fragmentation-prevention option required by specification 7.5
/// (IPv4 Don't-Fragment, no IPv6 Fragment header). socket2 0.6 exposes no
/// typed helper for these options, so this calls `setsockopt` directly.
///
/// # Errors
/// [`Status::Io`] when the OS refuses the option; `Socket::open` fails
/// closed rather than silently allowing fragmentation.
fn set_dont_fragment(socket: &UdpSocket, ipv6: bool) -> Result<(), Status> {
    #[cfg(unix)]
    {
        use std::os::unix::io::AsRawFd;

        #[cfg(target_os = "linux")]
        let (v4_level, v4_opt, v4_val) = (
            libc::IPPROTO_IP,
            libc::IP_MTU_DISCOVER,
            libc::IP_PMTUDISC_DO,
        );
        #[cfg(not(target_os = "linux"))]
        let (v4_level, v4_opt, v4_val) = (libc::IPPROTO_IP, libc::IP_DONTFRAG, 1);
        let (level, optname, value) = if ipv6 {
            (libc::IPPROTO_IPV6, libc::IPV6_DONTFRAG, 1)
        } else {
            (v4_level, v4_opt, v4_val)
        };
        // SAFETY: `fd` is borrowed from the live `socket`; `value` outlives
        // the call and `setsockopt` only reads `len` bytes from it.
        #[allow(unsafe_code)]
        let rc = unsafe {
            libc::setsockopt(
                socket.as_raw_fd(),
                level,
                optname,
                core::ptr::from_ref(&value).cast::<core::ffi::c_void>(),
                core::mem::size_of_val(&value) as libc::socklen_t,
            )
        };
        if rc != 0 {
            return Err(Status::Io);
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawSocket;
        use windows::Win32::Networking::WinSock as Winsock;

        // Windows has no IPv6 don't-fragment socket option; IPv6 paths rely
        // on the sender-side width bound (routers never fragment IPv6).
        if !ipv6 {
            let raw = socket.as_raw_socket();
            #[allow(unsafe_code)]
            // SAFETY: `raw` is the live socket handle; the 4-byte value
            // outlives the call.
            let rc = unsafe {
                Winsock::setsockopt(
                    Winsock::SOCKET(raw as usize),
                    Winsock::IPPROTO_IP.0,
                    Winsock::IP_DONTFRAGMENT,
                    Some(&1i32.to_ne_bytes()),
                )
            };
            if rc != 0 {
                return Err(Status::Io);
            }
        }
    }
    #[cfg(not(any(unix, windows)))]
    let _ = (socket, ipv6);
    Ok(())
}

/// Maps a send failure to a status, keeping message-too-large distinct
/// (specification 7.5) from generic I/O failure.
fn map_send_error(err: &std::io::Error) -> Status {
    #[cfg(unix)]
    if err.raw_os_error() == Some(libc::EMSGSIZE) {
        return Status::MessageTooLarge;
    }
    #[cfg(windows)]
    if err.raw_os_error() == Some(windows::Win32::Networking::WinSock::WSAEMSGSIZE.0) {
        return Status::MessageTooLarge;
    }
    Status::Io
}

fn send_datagram(
    len: usize,
    mut attempt: impl FnMut() -> std::io::Result<usize>,
) -> Result<(), Status> {
    let sent = attempt();
    #[cfg(target_os = "macos")]
    let sent = {
        let mut sent = sent;
        for micros in [100, 200, 400, 800] {
            if !sent
                .as_ref()
                .is_err_and(|err| err.raw_os_error() == Some(libc::ENOBUFS))
            {
                break;
            }
            // Darwin can reject a UDP send briefly while its output queue drains.
            std::thread::sleep(Duration::from_micros(micros));
            sent = attempt();
        }
        sent
    };
    if sent.map_err(|err| map_send_error(&err))? != len {
        return Err(Status::Io);
    }
    Ok(())
}

// Some systems reject a request above the kernel limit instead of
// clamping it. Retry smaller queues only while they improve the default.
fn request_buffer(mut bytes: usize, current: Option<usize>, mut set: impl FnMut(usize) -> bool) {
    while bytes != 0 && !set(bytes) {
        bytes /= 2;
        if current.is_none_or(|size| bytes <= size) {
            break;
        }
    }
}

/// A bound UDP socket. Caches the last configured receive timeout and
/// non-blocking mode to avoid redundant `setsockopt` calls per packet.
pub struct Socket {
    inner: UdpSocket,
    peer: Option<Address>,
    wait_mode: Cell<WaitMode>,
}

impl Socket {
    /// Binds an IPv4 or IPv6 datagram socket. `port` 0 picks an ephemeral
    /// port; `bind_ip` `None` binds the wildcard address.
    /// A nonzero buffer request applies to both directions, best effort.
    /// Inspect [`Self::buffer_sizes`] for the effective kernel settings.
    ///
    /// # Errors
    /// [`Status::Io`] when the address cannot be parsed or bound.
    pub fn open(
        bind_ip: Option<&str>,
        port: u16,
        ipv6: bool,
        rcvbuf_bytes: usize,
    ) -> Result<Self, Status> {
        let socket = if ipv6 {
            let ip = bind_ip.unwrap_or("::");
            let v6: Ipv6Addr = ip.parse().map_err(|_| Status::Io)?;
            UdpSocket::bind(SocketAddr::new(IpAddr::V6(v6), port))
        } else {
            let ip = bind_ip.unwrap_or("0.0.0.0");
            let v4: Ipv4Addr = ip.parse().map_err(|_| Status::Io)?;
            UdpSocket::bind(SocketAddr::new(IpAddr::V4(v4), port))
        }
        .map_err(|_| Status::Io)?;
        set_dont_fragment(&socket, ipv6)?;
        if rcvbuf_bytes > 0 {
            let sock_ref = socket2::SockRef::from(&socket);
            request_buffer(rcvbuf_bytes, sock_ref.recv_buffer_size().ok(), |bytes| {
                sock_ref.set_recv_buffer_size(bytes).is_ok()
            });
            request_buffer(rcvbuf_bytes, sock_ref.send_buffer_size().ok(), |bytes| {
                sock_ref.set_send_buffer_size(bytes).is_ok()
            });
        }
        Ok(Self {
            inner: socket,
            peer: None,
            wait_mode: Cell::new(WaitMode::Unset),
        })
    }

    /// Returns the OS-reported receive and send queue sizes in bytes.
    /// Kernel accounting can include overhead for each datagram.
    ///
    /// # Errors
    /// [`Status::Io`] if either socket option cannot be read.
    pub fn buffer_sizes(&self) -> Result<(usize, usize), Status> {
        let socket = socket2::SockRef::from(&self.inner);
        Ok((
            socket.recv_buffer_size().map_err(|_| Status::Io)?,
            socket.send_buffer_size().map_err(|_| Status::Io)?,
        ))
    }

    /// The bound local port.
    ///
    /// # Errors
    /// [`Status::Io`] when the address cannot be read.
    pub fn local_port(&self) -> Result<u16, Status> {
        self.inner
            .local_addr()
            .map(|a| a.port())
            .map_err(|_| Status::Io)
    }

    /// Associate this bound UDP socket with one destination for its remaining
    /// lifetime. The OS may then report asynchronous network errors directly.
    /// Datagrams already queued before this call still need source checks.
    ///
    /// # Errors
    /// [`Status::Invalid`] for a different second peer. Returns [`Status::Io`]
    /// if the OS cannot establish the association.
    pub fn connect_peer(&mut self, peer: Address) -> Result<(), Status> {
        if let Some(current) = self.peer {
            return if current == peer {
                Ok(())
            } else {
                Err(Status::Invalid)
            };
        }
        self.inner.connect(peer.0).map_err(|_| Status::Io)?;
        self.peer = Some(peer);
        Ok(())
    }

    /// Sends one datagram. macOS send-buffer exhaustion is retried briefly.
    ///
    /// # Errors
    /// [`Status::MessageTooLarge`] when the OS refuses the datagram for
    /// exceeding the path MTU with fragmentation prevented. Returns
    /// [`Status::Invalid`] on a connected socket for a different destination, or
    /// [`Status::Io`] on other OS failure or short send.
    pub fn send(&self, dst: Address, buf: &[u8]) -> Result<(), Status> {
        match self.peer {
            Some(peer) if peer != dst => Err(Status::Invalid),
            Some(_) => send_datagram(buf.len(), || self.inner.send(buf)),
            None => send_datagram(buf.len(), || self.inner.send_to(buf, dst.0)),
        }
    }

    fn configure_wait(&self, timeout_ms: Option<u32>) -> Result<(), Status> {
        let desired = match timeout_ms {
            Some(0) => WaitMode::NonBlocking,
            Some(ms) => WaitMode::TimeoutMs(ms),
            None => WaitMode::Blocking,
        };
        let current = self.wait_mode.get();
        if current == desired {
            return Ok(());
        }
        match desired {
            WaitMode::NonBlocking => {
                self.inner.set_nonblocking(true).map_err(|_| Status::Io)?;
            }
            WaitMode::Blocking => {
                if current == WaitMode::NonBlocking {
                    self.inner.set_nonblocking(false).map_err(|_| Status::Io)?;
                }
                self.inner.set_read_timeout(None).map_err(|_| Status::Io)?;
            }
            WaitMode::TimeoutMs(ms) => {
                if current == WaitMode::NonBlocking {
                    self.inner.set_nonblocking(false).map_err(|_| Status::Io)?;
                }
                self.inner
                    .set_read_timeout(Some(Duration::from_millis(u64::from(ms))))
                    .map_err(|_| Status::Io)?;
            }
            WaitMode::Unset => unreachable!(),
        }
        self.wait_mode.set(desired);
        Ok(())
    }

    /// Waits up to `timeout_ms` for the first datagram, then drains immediately
    /// available packets into the batch. Zero polls. A timeout leaves the batch
    /// empty. Linux uses recvmmsg. macOS drains queued packets with `MSG_DONTWAIT`.
    ///
    /// # Errors
    /// [`Status::State`] if unread outcomes remain, or [`Status::Io`] on a socket error.
    pub fn fill_batch(&self, batch: &mut ReceiveBatch, timeout_ms: u32) -> Result<(), Status> {
        if batch.peek().is_some() {
            return Err(Status::State);
        }
        batch.next = 0;
        batch.len = 0;
        #[cfg(target_os = "linux")]
        self.fill_linux_batch(batch, timeout_ms)?;
        #[cfg(not(target_os = "linux"))]
        {
            let outcome = self.receive_timeout(&mut batch.buffers[0], Some(timeout_ms))?;
            if outcome != RecvOutcome::Timeout {
                batch.outcomes[0] = outcome;
                batch.len = 1;
                #[cfg(target_os = "macos")]
                for index in 1..BATCH_SIZE {
                    let next = self.receive_flags(&mut batch.buffers[index], libc::MSG_DONTWAIT)?;
                    if next == RecvOutcome::Timeout {
                        break;
                    }
                    batch.outcomes[index] = next;
                    batch.len += 1;
                }
            }
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    fn fill_linux_batch(&self, batch: &mut ReceiveBatch, timeout_ms: u32) -> Result<(), Status> {
        use std::os::fd::AsRawFd;

        self.configure_wait(Some(timeout_ms))?;
        let mut addresses: [socket2::SockAddrStorage; BATCH_SIZE] =
            std::array::from_fn(|_| socket2::SockAddrStorage::zeroed());
        let mut iovecs: [libc::iovec; BATCH_SIZE] = std::array::from_fn(|index| libc::iovec {
            iov_base: batch.buffers[index].as_mut_ptr().cast(),
            iov_len: batch.buffers[index].len(),
        });
        let mut messages: [libc::mmsghdr; BATCH_SIZE] = std::array::from_fn(|index| {
            let address = &mut addresses[index];
            // SAFETY: msghdr contains raw pointers, integer fields and ABI
            // padding. Zero initializes unused fields, including musl's private padding.
            #[allow(unsafe_code)]
            let mut header: libc::msghdr = unsafe { core::mem::zeroed() };
            header.msg_name = core::ptr::from_mut(address).cast();
            header.msg_namelen = address.size_of();
            header.msg_iov = &raw mut iovecs[index];
            header.msg_iovlen = 1;
            libc::mmsghdr {
                msg_hdr: header,
                msg_len: 0,
            }
        });
        // SAFETY: Each message has a distinct live address and iovec, and
        // each iovec points to a distinct writable packet buffer. A null
        // recvmmsg timeout leaves the configured socket deadline in charge.
        #[allow(unsafe_code)]
        let count = unsafe {
            libc::recvmmsg(
                self.inner.as_raw_fd(),
                messages.as_mut_ptr(),
                BATCH_SIZE as libc::c_uint,
                (libc::MSG_WAITFORONE | libc::MSG_TRUNC) as _,
                core::ptr::null_mut(),
            )
        };
        if count < 0 {
            return match std::io::Error::last_os_error().kind() {
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut => Ok(()),
                _ => Err(Status::Io),
            };
        }
        for (index, (message, address)) in messages
            .into_iter()
            .zip(addresses)
            .take(count as usize)
            .enumerate()
        {
            // SAFETY: The kernel initialized the returned IPv4/IPv6 addresses
            // and reports their length in the corresponding message header.
            #[allow(unsafe_code)]
            let from = unsafe { socket2::SockAddr::new(address, message.msg_hdr.msg_namelen) };
            let from = Address(from.as_socket().ok_or(Status::Io)?);
            batch.outcomes[index] = received(
                from,
                message.msg_len as usize,
                batch.buffers[index].len(),
                message.msg_hdr.msg_flags & libc::MSG_TRUNC != 0,
            );
        }
        batch.len = count as usize;
        Ok(())
    }

    /// Receives one datagram into `buf`, distinguishing timeout, empty,
    /// truncated, and complete payloads.
    ///
    /// `Some(0)` performs a non-blocking poll; `None` blocks indefinitely.
    ///
    /// # Errors
    /// [`Status::Io`] on OS failure other than timeout/would-block.
    pub fn receive_timeout(
        &self,
        buf: &mut [u8],
        timeout_ms: Option<u32>,
    ) -> Result<RecvOutcome, Status> {
        self.configure_wait(timeout_ms)?;

        #[cfg(target_os = "linux")]
        let flags = libc::MSG_TRUNC;
        #[cfg(not(target_os = "linux"))]
        let flags = 0;
        self.receive_flags(buf, flags)
    }

    fn receive_flags(&self, buf: &mut [u8], in_flags: i32) -> Result<RecvOutcome, Status> {
        let buf_len = buf.len();
        // `std::net::UdpSocket::recv_from` cannot expose `msg_flags`
        // (`MSG_TRUNC`), so every platform calls
        // `socket2::recv_from_vectored_with_flags` directly into `buf`.
        // SAFETY: `buf` is a valid, initialized, uniquely borrowed `&mut [u8]`.
        // `recvmsg` only writes valid initialized bytes (never uninit bytes) into it.
        #[allow(unsafe_code)]
        let uninit = unsafe {
            core::slice::from_raw_parts_mut(buf.as_mut_ptr().cast::<MaybeUninit<u8>>(), buf_len)
        };
        let mut bufs = [socket2::MaybeUninitSlice::new(uninit)];
        let sock_ref = socket2::SockRef::from(&self.inner);
        // Linux requires input MSG_TRUNC to report the full wire length; on
        // macOS/BSD and Windows the kernel sets the output msg_flags instead.
        let res = sock_ref
            .recv_from_vectored_with_flags(&mut bufs, in_flags)
            .map(|(len, flags, addr)| {
                let from = Address(addr.as_socket().expect("IPv4/IPv6 UDP socket"));
                received(from, len, buf_len, flags.is_truncated())
            });

        match res {
            Ok(outcome) => Ok(outcome),
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                Ok(RecvOutcome::Timeout)
            }
            Err(_) => Err(Status::Io),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "macos")]
    #[test]
    fn udp_send_recovers_from_transient_enobufs_and_bounds_persistent_failure() {
        let mut calls = 0;
        assert_eq!(
            Ok(()),
            send_datagram(1430, || {
                calls += 1;
                if calls == 1 {
                    Err(std::io::Error::from_raw_os_error(libc::ENOBUFS))
                } else {
                    Ok(1430)
                }
            })
        );
        assert_eq!(calls, 2);

        calls = 0;
        assert_eq!(
            Err(Status::Io),
            send_datagram(1430, || {
                calls += 1;
                Err(std::io::Error::from_raw_os_error(libc::ENOBUFS))
            })
        );
        assert!((2..=8).contains(&calls));

        calls = 0;
        assert_eq!(
            Err(Status::MessageTooLarge),
            send_datagram(1430, || {
                calls += 1;
                Err(std::io::Error::from_raw_os_error(libc::EMSGSIZE))
            })
        );
        assert_eq!(calls, 1);
    }

    #[test]
    fn connected_peer_keeps_the_port_and_only_sends_to_its_single_destination() {
        for (ip, v6) in [("127.0.0.1", false), ("::1", true)] {
            let mut tx = Socket::open(Some(ip), 0, v6, 0).unwrap();
            let rx = Socket::open(Some(ip), 0, v6, 0).unwrap();
            let other = Socket::open(Some(ip), 0, v6, 0).unwrap();
            let address =
                |socket: &Socket| Address::parse(ip, socket.local_port().unwrap()).unwrap();
            let local = address(&tx);
            let peer = address(&rx);
            let foreign = address(&other);
            tx.connect_peer(peer).unwrap();
            tx.connect_peer(peer).unwrap();
            assert_eq!(tx.connect_peer(foreign), Err(Status::Invalid));
            assert_eq!(tx.send(foreign, b"wrong"), Err(Status::Invalid));
            assert_eq!(address(&tx), local);
            tx.send(peer, b"picture").unwrap();
            let mut buf = [0; 16];
            assert_eq!(
                rx.receive_timeout(&mut buf, Some(1000)).unwrap(),
                RecvOutcome::Datagram {
                    len: 7,
                    from: local
                }
            );
            assert_eq!(&buf[..7], b"picture");
            other.send(local, b"other").unwrap();
            rx.send(local, b"ack").unwrap();
            assert_eq!(
                tx.receive_timeout(&mut buf, Some(1000)).unwrap(),
                RecvOutcome::Datagram { len: 3, from: peer }
            );
            assert_eq!(&buf[..3], b"ack");
            assert_eq!(
                tx.receive_timeout(&mut buf, Some(0)).unwrap(),
                RecvOutcome::Timeout
            );
        }
    }

    #[test]
    fn loopback_round_trip_empty_truncated_and_timeout() {
        let a = Socket::open(Some("127.0.0.1"), 0, false, 0).unwrap();
        let b = Socket::open(Some("127.0.0.1"), 0, false, 0).unwrap();
        let dst = Address::parse("127.0.0.1", b.local_port().unwrap()).unwrap();

        a.send(dst, b"prism").unwrap();
        let mut buf = [0u8; 64];
        match b.receive_timeout(&mut buf, Some(1000)).unwrap() {
            RecvOutcome::Datagram { len, from } => {
                assert_eq!(5, len);
                assert_eq!(b"prism", &buf[..len]);
                assert_eq!(a.local_port().unwrap(), from.port());
                assert_eq!(4, from.peer().ip_slice().len());
            }
            other => panic!("expected Datagram, got {other:?}"),
        }

        a.send(dst, b"").unwrap();
        match b.receive_timeout(&mut buf, Some(1000)).unwrap() {
            RecvOutcome::Empty { .. } => {}
            other => panic!("expected Empty, got {other:?}"),
        }

        // Truncation is detected on every platform now (recv_from_vectored_with_flags).
        let big = [0xABu8; 100];
        a.send(dst, &big).unwrap();
        match b.receive_timeout(&mut buf, Some(1000)).unwrap() {
            RecvOutcome::Truncated { full_len, .. } => {
                assert!(full_len >= buf.len());
            }
            other => panic!("expected Truncated, got {other:?}"),
        }

        assert_eq!(
            RecvOutcome::Timeout,
            b.receive_timeout(&mut buf, Some(0)).unwrap()
        );
        assert_eq!(
            RecvOutcome::Timeout,
            b.receive_timeout(&mut buf, Some(1)).unwrap()
        );
        assert_eq!(Err(Status::Invalid), Address::parse_ipv4("not-an-ip", 1));
    }

    #[test]
    fn buffer_request_retries_without_shrinking_a_working_default() {
        let mut attempts = Vec::new();
        request_buffer(4 << 20, Some(64 << 10), |bytes| {
            attempts.push(bytes);
            bytes <= 1 << 20
        });
        assert_eq!(attempts, [4 << 20, 2 << 20, 1 << 20]);
        attempts.clear();
        request_buffer(512 << 10, Some(192 << 10), |bytes| {
            attempts.push(bytes);
            false
        });
        assert_eq!(attempts, [512 << 10, 256 << 10]);
        attempts.clear();
        request_buffer(128, None, |bytes| {
            attempts.push(bytes);
            false
        });
        assert_eq!(attempts, [128]);
        let socket = Socket::open(Some("127.0.0.1"), 0, false, DEFAULT_RCVBUF_BYTES).unwrap();
        let (receive, send) = socket.buffer_sizes().unwrap();
        assert!(receive > 0 && send > 0);
    }

    #[test]
    fn batch_preserves_order_and_distinct_receive_outcomes() {
        for (ip, v6) in [("127.0.0.1", false), ("::1", true)] {
            let tx = Socket::open(Some(ip), 0, v6, 0).unwrap();
            let rx = Socket::open(Some(ip), 0, v6, 0).unwrap();
            let dst = Address::parse(ip, rx.local_port().unwrap()).unwrap();
            let from = Address::parse(ip, tx.local_port().unwrap()).unwrap();
            tx.send(dst, b"a").unwrap();
            tx.send(dst, b"").unwrap();
            tx.send(dst, &[5; 80]).unwrap();
            tx.send(dst, b"b").unwrap();

            let mut batch = ReceiveBatch::new(16).unwrap();
            // Even loopback can deliver the fourth packet after the first
            // drain. A batch waits for one packet and then polls the queue.
            rx.fill_batch(&mut batch, 100).unwrap();
            assert!((1..=4).contains(&batch.len));
            assert_eq!(rx.fill_batch(&mut batch, 0), Err(Status::State));
            for expected in [b"a".as_slice(), b"", &[5; 80], b"b"] {
                if batch.peek().is_none() {
                    rx.fill_batch(&mut batch, 100).unwrap();
                }
                let (outcome, payload) = batch.pop().unwrap();
                match expected.len() {
                    0 => assert_eq!(outcome, RecvOutcome::Empty { from }),
                    1 => {
                        assert_eq!(outcome, RecvOutcome::Datagram { len: 1, from });
                        assert_eq!(payload, expected);
                    }
                    _ => {
                        let RecvOutcome::Truncated {
                            full_len,
                            from: addr,
                        } = outcome
                        else {
                            panic!("expected a truncated datagram");
                        };
                        assert_eq!(addr, from);
                        #[cfg(target_os = "linux")]
                        assert_eq!(full_len, 80);
                        #[cfg(not(target_os = "linux"))]
                        assert!(full_len >= 16);
                        assert_eq!(payload, []);
                    }
                }
            }
            assert!(batch.peek().is_none());
            rx.fill_batch(&mut batch, 0).unwrap();
            assert!(batch.pop().is_none());
            tx.send(dst, b"c").unwrap();
            rx.fill_batch(&mut batch, 100).unwrap();
            assert_eq!(
                batch.pop(),
                Some((RecvOutcome::Datagram { len: 1, from }, b"c".as_slice()))
            );
            assert!(batch.pop().is_none());
        }
    }

    #[test]
    fn send_error_maps_emsgsize_to_message_too_large() {
        #[cfg(unix)]
        let too_large = std::io::Error::from_raw_os_error(libc::EMSGSIZE);
        #[cfg(windows)]
        let too_large =
            std::io::Error::from_raw_os_error(windows::Win32::Networking::WinSock::WSAEMSGSIZE.0);
        #[cfg(not(any(unix, windows)))]
        let too_large = std::io::Error::new(std::io::ErrorKind::InvalidInput, "oversized");
        assert_eq!(Status::MessageTooLarge, map_send_error(&too_large));

        let generic = std::io::Error::new(std::io::ErrorKind::PermissionDenied, "denied");
        assert_eq!(Status::Io, map_send_error(&generic));
    }

    #[test]
    fn ipv6_loopback_round_trip() {
        let a = Socket::open(Some("::1"), 0, true, 0).unwrap();
        let b = Socket::open(Some("::1"), 0, true, 0).unwrap();
        let dst = Address::parse_ipv6("::1", b.local_port().unwrap()).unwrap();

        a.send(dst, b"prism6").unwrap();
        let mut buf = [0u8; 64];
        match b.receive_timeout(&mut buf, Some(1000)).unwrap() {
            RecvOutcome::Datagram { len, from } => {
                assert_eq!(6, len);
                assert_eq!(b"prism6", &buf[..len]);
                assert_eq!(a.local_port().unwrap(), from.port());
                assert_eq!(16, from.peer().ip_slice().len());
            }
            other => panic!("expected Datagram, got {other:?}"),
        }
    }
}
