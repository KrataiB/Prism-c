# API contracts

Prism uses Rust 1.100 or later and Rust edition 2024. Protocol versions
are independent of library version 0.2.0.

The `prism` crate exposes `prism::crypto`, `prism::session`, `prism::control`,
`prism::admission`, `prism::identity`, `prism::negotiation`, and `prism::noise`.
The `prism-platform` crate provides UDP, key-file, clock, and random adapters.

## Ownership and lifetime

Use one exclusive owner for a mutable context. `Session`, `MediaContext`,
`Handshake`, `AudioReceiver`, and `media::Receiver` implement `Send` and allow
exclusive ownership transfer. Share responder admission through
`Arc<Mutex<Admission>>`. A `p1::Receiver` with a non-`Send` `Reserve`
implementation is also non-`Send`. The application supplies synchronization
and the event loop. The protocol library starts no threads.

A constructor returns a handle or an error. On failure, the constructor
releases any resources it acquired. Use `zeroize` or `zeroize_all` for explicit
teardown. `Drop` handles automatic cleanup for `Session`, `MediaContext`,
`Handshake`, `KeyPair`, `PairingRecord`, and `CookieCtx`.

A P2 strip callback borrows receiver storage for the duration of the callback.
`media::receiver::Receiver::ingest_owned` returns the validated header and
transfers ownership of a completed coded strip. The strip can outlive the
receive call. Return it through `recycle_strip` after use. Report inter-coded
decode results synchronously for the matching frame and strip.

The receiver allocates strip buffers at construction. After an owned receive,
a later packet can enter the vacant slot. The receiver obtains a buffer from
the bounded pool or allocates a replacement.

A session owns a stable media context. `Session::media` lends it in the
`Established` and `Rekeying` states. The session retains ownership throughout
that borrow. The handle address stays constant during rekey. The previous
`agreed` parameters remain in effect until the session verifies the new
`HELLO_CONFIRM`. Closed sessions and sessions before establishment fail
operations before they use key data.

Drop receivers before you drop their session. The borrow checker rejects a
reference that outlives the session. `MediaContext`, `Handshake`, `CookieCtx`,
`KeyPair`, and `PairingRecord` keep secret key bytes and expanded AEAD key
schedules private.

A shared `Arc<Mutex<Admission>>` must outlive its responder sessions. The
session that produces a cached response owns it. Route retransmissions to
that session. Close, drop, and expiry of a pending rekey invalidate its cached
responses. A replacement session requires the state that owns a cached
response to use it.

Constructors copy configuration values and required credential bytes.
Callbacks and borrowed buffers remain borrowed for the call.

## Buffers and errors

Lengths and capacities use bytes unless the field specifies pixels, rows,
bits, or samples. The API borrows inputs for the call. Supply readable and
writable slices of the declared size. Use separate input and output buffers
unless the API explicitly permits overlap.

The `prism_core::types::Error` enum defines `Status(Status)` and
`Io(std::io::Error)`. An allocation failure returns `Error::Status(Status::OutOfMemory)`.
With fragmentation off, the adapter returns `Status::MessageTooLarge` (`-107`)
when a send exceeds the path MTU. Generic I/O failure uses `Status::Io`.
`Status::code` gives the numeric wire value. `P2Old`, `P2Dup`, and `P2Stale`
are nonnegative statuses for old, duplicate, and stale input, respectively.

`Session::on_hello_init` returns `HelloInitOutcome::{Resp(len), Retry(len)}`.
`Retry(len)` gives the encoded length of a cookie challenge as a successful
retry outcome. The encoder returns the coded length. The decoder returns `()`
on success. On error, it discards partial decoded pixels. The API rejects an
invalid configuration before allocation arithmetic or output writes.

## Time and I/O

### Cancel setup

`Sender::connect_interruptible` and `BoundReceiver::accept_interruptible`
accept a caller-owned `AtomicBool`. Set the flag from another thread to stop
setup at a UDP poll boundary. These methods poll at most 100 ms at a time.
They return `SdkError::Handshake` on cancellation. `Sender::connect` and
`BoundReceiver::accept` keep their original contracts.

### Send, receive, and store native T4 NV12

Choose `PixelFormat::Nv12` on both peers. Use `Sender::connect_with_pixel_format`
for the sender. Use `Receiver::bind_with_pixel_format` for the receiver.
The listener supports `BoundReceiver::accept_interruptible`.

`Sender::send_frame_buffer` borrows a `FrameBuffer` for one send. It checks
the dimensions and pixel format against the session. It uses the buffer's
90 kHz PTS. `Receiver::recv_frame_buffer` returns an owned `ReceivedFrameBuffer`.
It uses the same metadata and display policy as `recv_frame`.

`HoldPrevious` retains the current PTS and marks each strip that arrived or
that FEC repaired. The receiver uses local BT.709 limited-range color metadata.
Prism defines no wire fields for those attributes.

Use `PxvWriter::create_with_pixel_format` and `write_frame_buffer` to write
packed pictures. Use `PxvReader::read_frame_buffer` to read them. The PXV v1
header selects `yuv422p` or `nv12`. The planar `VideoFrame` API uses `yuv422p`.

### Supply time and receive datagrams

The protocol core accepts monotonic nanoseconds from the caller. Use one
monotonic clock for all timestamps in a context. The platform clock is
`prism_platform::clock::monotonic_ns`. Pacing accepts a `PaceClock` and returns
`Result<u64, PaceError>`. The pacer uses only the supplied clock and runs on the
caller thread. Applications drive session ticks and receiver expiry.

The platform adapter owns sockets, OS conversion, monotonic clock access, and
protected identity files. `PeerAddr` stores a validated `PeerIp::{V4, V6}` and
a port in host byte order.

`udp::Socket::receive_timeout` returns `Timeout`, `Empty`, `Truncated`, or
`Datagram`. Use `Some(0)` for a non-blocking poll. `udp::Socket::fill_batch`
waits for the first datagram. It writes up to 16 outcomes on Linux and one on
other platforms. `ReceiveBatch::pop` lends the payload until the next mutable
batch operation.

The adapter uses `MSG_TRUNC` on Linux to obtain the full wire length. On
macOS, BSD, and Windows, it uses the truncation flag from the socket call.
On Unix, the adapter requests the configured `SO_RCVBUF` size. The default
is 4 MB per specification section 7.8. This lets the socket queue a burst
for a full frame while the application reads it.

### Protect identity files

The adapter uses `create_new` to create a temporary file with a random name.
On Unix, it creates the file with mode `0600`. The adapter removes the
file on failure and uses `hard_link` to refuse an overwrite atomically.
On Windows, the file inherits its parent directory ACL. Keep the parent
directory private. The adapter reads at most `KEY_LEN + 1` bytes into a
zeroized stack buffer when it loads a key.

## Platforms

| Platform | Verification | Hardware codec backend |
| --- | --- | --- |
| macOS (arm64/x86_64) | Build, tests, and CI | `VideoToolbox` (`prism-hw`) |
| Windows (x86_64) | Build, CI, and cross-check from macOS | Media Foundation transforms |
| Linux (x86_64) | Build, CI, and cross-check from macOS | V4L2 memory-to-memory on supported devices |
| Other targets | Compile check | The `prism-hw` fallback returns `VtError::Unsupported`. |

The core, crypto, media, session, and SDK crates share the same protocol
implementation across these platforms. Use the software codecs in
`prism-media` and the SDK independently of the optional `prism-hw` crate.

## Adaptive video transport

Each sender sets its adaptive mode independently. The CLI option `--adaptive`
enables the mode for VideoToolbox and V4L2 H.264 and HEVC streams. The device
must accept live bitrate changes. [Video migration guide](adaptive-video-migration.md)
