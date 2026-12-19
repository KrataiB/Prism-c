# API contracts

Prism is a Zig library (0.17+). Protocol versions are independent of library
version 0.2.0. `src/prism.zig` is the only public library root; the optional
`prism-posix` module (`src/platform/posix/root.zig`) provides the UDP and
key-file adapters. Applications use these modules, not files under `src/`
directly.

## Ownership and lifetime

Each mutable context is owned by one thread. The application supplies any
synchronization and event loop. The library starts no threads. Factory
functions return the handle or an error and release partially acquired
resources on failure. Destroy functions accept null. Callers release a
successful handle exactly once.

P2 strip callback views borrow receiver storage for the duration of the
callback. Inter-coded decode results must be reported synchronously for the
matching frame/strip. Copy bytes before retaining them for asynchronous
processing. Receiver allocation happens at construction; packet ingestion does
not allocate new receiver buffers.

A session owns a stable media context. `Session.getMedia` lends it only when
established. It is never destroyed by the borrower. Rekey preserves the handle
address. Closed or pre-establishment operations fail before using key data.
Destroy receivers before destroying their session; a pointer retained after
session destruction is invalid. Accessors do not expose raw key schedules.

A shared admission context must outlive its responder sessions. Its cached
responses belong to the session that produced them; route retransmissions back
to that handle. Close, destruction and pending-rekey expiry invalidate those
responses. A replacement session cannot use a cached response without its state.

Configuration values and required credential bytes are copied at construction;
callback function pointers and caller user pointers remain borrowed. Destroying
contexts zeroizes retained secrets. A provisioning keypair remains a value
type; the caller invokes `identity.zeroizeKeypair` when finished with its
private bytes.

## Buffers and errors

Lengths and capacities are in bytes unless a field explicitly denotes pixels,
rows, bits, or samples. Inputs remain borrowed for the call. The caller supplies
valid readable/writable slices of the declared size. Separate input and output
buffers unless the individual API explicitly permits overlap.

Errors are the shared `Status` error set in `src/types.zig`; `statusValue`
gives their numeric wire value. Nonnegative P2 statuses also distinguish old,
duplicate, and stale input (`P2_Old`, `P2_Dup`, `P2_Stale`). Codec encode
returns the encoded length; decode returns `void` or an error. Codec errors
discard partial decoded pixels. Invalid configuration must fail before
allocation arithmetic or output writes.

## Time and I/O

The protocol core accepts monotonic nanoseconds from its caller (see
`udp.monotonicNs` in the adapter). All timestamps for a context use the same
monotonic clock. Pacing keeps an injected clock and sleep callback; it neither
reads a wall clock nor creates a worker. Applications drive session ticks and
receiver expiry explicitly.

The POSIX adapter owns sockets, OS conversion, monotonic clock access and
protected identity files. Peer addresses contain 4 or 16 binary bytes and a
host-order port. UDP timeout, an empty datagram, truncation, and an I/O failure
are distinct results. Key creation refuses overwrite; existing identity
contents survive failure.

The adapter raises SO_RCVBUF to the requested size (4 MB by default, spec 7.8)
so a full frame's burst is not dropped while the application drains the socket.
