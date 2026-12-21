# API contracts

Prism is a Rust library (1.100+, edition 2024). Protocol versions are
independent of library version 0.2.0. The `prism` crate is the public library
root (flattened module paths: `prism::crypto`, `prism::session`,
`prism::control`, `prism::admission`, `prism::identity`, `prism::negotiation`,
`prism::noise`); the `prism-platform` crate provides the UDP, key-file, clock
and random adapters.

## Ownership and lifetime

Each mutable context is designed for exclusive ownership (`Session`,
`MediaContext`, `Handshake`, `AudioReceiver`, and `media::Receiver` all
auto-implement `Send` for exclusive `&mut` ownership transfer; shared responder
admission uses `Arc<Mutex<Admission>>`). `p1::Receiver` is `!Send` when
wrapping a non-`Send` `Reserve` implementation. The application supplies any
synchronization and event loop. The library starts no threads.
Constructors return the handle or an error and release partially acquired
resources on failure. Teardown happens explicitly (`zeroize`/`zeroize_all`) or
automatically through `Drop` (including `Session`, `MediaContext`, `Handshake`,
`KeyPair`, `PairingRecord`, and `CookieCtx`).

P2 strip callback views borrow receiver storage for the duration of the
callback. Inter-coded decode results must be reported synchronously for the
matching frame/strip. Copy bytes before retaining them for asynchronous
processing. Receiver allocation happens at construction; packet ingestion does
not allocate new receiver buffers.

A session owns a stable media context. `Session::media` lends it only when
established or rekeying. It is never destroyed by the borrower. Rekey preserves
the handle address and keeps the previous `agreed` parameters until the new
`HELLO_CONFIRM` verifies. Closed or pre-establishment operations fail before
using key data. Drop receivers before dropping their session; a reference
retained after session destruction is rejected by the borrow checker. Secret
key bytes and expanded AEAD key schedules stay private inside `MediaContext`,
`Handshake`, `CookieCtx`, `KeyPair`, and `PairingRecord`.

A shared admission context (`Arc<Mutex<Admission>>`) must outlive its responder
sessions. Its cached responses belong to the session that produced them; route
retransmissions back to that handle. Close, drop, and pending-rekey expiry
invalidate those responses. A replacement session cannot use a cached response
without its state.

Configuration values and required credential bytes are copied at construction;
callback closures and borrowed buffers remain borrowed for the call.

## Buffers and errors

Lengths and capacities are in bytes unless a field explicitly denotes pixels,
rows, bits, or samples. Inputs remain borrowed for the call. The caller supplies
valid readable/writable slices of the declared size. Separate input and output
buffers unless the individual API explicitly permits overlap.

Errors use the shared `Error` enum (`Status(Status)`, `Io(std::io::Error)`) in
`prism_core::types`; allocation failures map to `Error::Status(Status::OutOfMemory)`.
A send refused for exceeding the path MTU with fragmentation prevented maps to
`Status::MessageTooLarge` (`-107`), distinct from generic `Status::Io`.
`Status::code` gives the numeric wire value. Nonnegative P2 statuses distinguish
old, duplicate, and stale input (`P2Old`, `P2Dup`, `P2Stale`).
`Session::on_hello_init` returns `HelloInitOutcome::{Resp(len), Retry(len)}` so
cookie challenges carry their exact encoded byte length rather than an error.
Codec encode returns the encoded length; decode returns `()` or an error and
discards partial decoded pixels. Invalid configuration fails before allocation
arithmetic or output writes.

## Time and I/O

The SDK's `Sender::connect_interruptible` and
`BoundReceiver::accept_interruptible` accept a caller-owned `AtomicBool`.
Set it from another thread to stop setup at a UDP poll boundary. These methods
poll at most 100 ms at a time and return `SdkError::Handshake` on cancellation.
`Sender::connect` and `BoundReceiver::accept` retain their original contracts.

For native T4 NV12, choose `PixelFormat::Nv12` on both peers through
`Sender::connect_with_pixel_format` and `Receiver::bind_with_pixel_format`.
The returned listener supports `BoundReceiver::accept_interruptible`.
`Sender::send_frame_buffer` borrows `FrameBuffer` for one send, checks its
dimensions and pixel format against the session, and uses its 90 kHz PTS.
`Receiver::recv_frame_buffer` returns an owned `ReceivedFrameBuffer` with the
same metadata and display policy as `recv_frame`. A frame produced by
`HoldPrevious` contains the current PTS and marks which strips actually
arrived or were repaired. The receiver uses local BT.709 limited-range color
metadata because Prism does not signal those attributes.

Use `PxvWriter::create_with_pixel_format`, `write_frame_buffer` and
`PxvReader::read_frame_buffer` for packed pictures. In v1, the header selects
`yuv422p` or `nv12`. The planar `VideoFrame` APIs continue to use `yuv422p`.

The protocol core accepts monotonic nanoseconds from its caller (see
`prism_platform::clock::monotonic_ns`). All timestamps for a context use the
same monotonic clock. Pacing takes an injected `PaceClock` trait and returns
`Result<u64, PaceError>`; it neither reads a wall clock nor creates a worker.
Applications drive session ticks and receiver expiry explicitly.

The platform adapter owns sockets, OS conversion, monotonic clock access and
protected identity files. `PeerAddr` stores a validated `PeerIp::{V4, V6}` and
host-order port. `udp::Socket::receive_timeout` returns `RecvOutcome`
distinguishing `Timeout`, `Empty`, `Truncated`, and `Datagram`, with `Some(0)`
performing a non-blocking poll. Truncation is detected on every platform via
`socket2::recv_from_vectored_with_flags`; Linux passes input `MSG_TRUNC` so the
kernel reports the full wire length, while macOS/BSD and Windows set the output
`msg_flags`. Key creation uses random temporary files with `create_new` (mode
0600 on Unix), cleans up on failure, and refuses overwrite atomically via
`hard_link`. On Windows there is no mode bit: the file inherits the parent
directory ACL, so callers must keep that directory private. Key loading reads at
most `KEY_LEN + 1` bytes into a zeroized stack buffer.

The adapter raises `SO_RCVBUF` to the requested size (4 MB by default, spec 7.8)
on Unix so a full frame's burst is not dropped while the application drains the
socket.

## Platforms

| Platform | Status | Hardware codec backend |
| --- | --- | --- |
| macOS (arm64/x86_64) | Built, tested and CI-run | `VideoToolbox` (`prism-hw`) |
| Windows (x86_64) | Built, CI-run; cross-checked from macOS | Media Foundation transforms |
| Linux (x86_64) | Built, CI-run; cross-checked from macOS | V4L2 memory-to-memory when a device exists |
| Other targets | Compile-checked | `prism-hw` fallback returns `VtError::Unsupported` |

The core, crypto, media, session, platform and SDK crates are pure Rust and
behave identically on all three systems; only socket buffer sizing (Unix) and
file modes (Unix) differ, as described above. `prism-hw` is optional: the
software codecs in `prism-media` and the SDK build and run everywhere.

## Adaptive video transport

The SDK's display policy and external encoder integration are described in the
[video migration guide](adaptive-video-migration.md). The runtime adaptive path is opt-in and runs independently for each sender.
The CLI exposes it through `--adaptive` on VideoToolbox and V4L2 H.264
and HEVC streams when the device accepts live bitrate changes.
