# Prism Protocol (Zig Reference Implementation)

Zig implementation of the **Prism** low-latency 8-bit 4:2:2 video transport
protocol specified in [`prism-specification.md`](prism-specification.md), using
Zig's standard library (`std.crypto`, `std.Io`) instead of OpenSSL, Meson or C.

## Architecture

Layer direction is `types`/`protocol`/`bytes` -> `crypto` -> `p1`, `codec`,
`pacing` -> `media` -> `session` -> `platform`; lower layers never import
higher ones. `src/prism.zig` is the public facade.

- **Foundation (`src/types.zig`, `src/protocol.zig`, `src/bytes.zig`,
  `src/crypto.zig`)** - shared status registry, wire constants and enums,
  byte-order helpers, and the only module importing `std.crypto` (AEAD,
  SHA-256, HMAC, HKDF, X25519, constant-time compare, zeroization).
- **P1 (`src/p1/`)** - 12-byte strip wire framing, strip-local XOR parity
  recovery, inline and direct-reassembly receiver.
- **Codec (`src/codec/`)** - 1080p 4:2:2 nine-strip row tables, staggered IDR
  refresh, and lossless codecs **L1, L2, L3, T3, T4** with strict rejection rules.
- **P2.1 (`src/media/`)** - 24-byte media/control/feedback/audio framing,
  AES-128-GCM and ChaCha20-Poly1305 AEAD, the 4-frame sliding-window receiver
  with AEAD-before-state ordering, epoch key schedule with grace window,
  audio reassembly and lip sync, and the LPT strip scheduler.
- **Pacer (`src/pacing/`)** - integer nanosecond token-bucket pacer with exact
  fractional credit and caller-owned clock/sleep.
- **P3 (`src/session/`)** - X25519 identity and fingerprints, six-digit pairing
  codes and pairing records, Noise rev 34 IK/IKpsk2 over all four suites,
  stateless HMAC cookies, rate limiting and a bounded duplicate cache, TLV
  negotiation, HKDF derivation into P2.1, the control plane and the session
  lifecycle state machine.
- **POSIX adapter (`src/platform/posix/`, module `prism-posix`)** - the only
  code touching sockets, key files and clocks (`std.Io.net` UDP, atomic 0600
  key files).

## Build & Test

Requires Zig 0.17 or newer and Python 3 with `cryptography` for the Noise
interop check.

```sh
zig build                          # library
zig build test                     # all unit suites
zig build test-integration         # real loopback UDP end-to-end test
zig fmt --check src tests build.zig # formatting
```

Noise interoperability (independent Python implementation against
`tests/fixtures/noise.json`):

```sh
zig build-exe --dep prism -Mroot=tests/support/noise_vector.zig \
    -Mprism=src/prism.zig -femit-bin=noise_vector
python3 tests/interop/verify_noise_interop.py ./noise_vector tests/fixtures/noise.json
```

Design decisions are recorded in [`docs/decisions/`](docs/decisions/); the
compatibility contract is the wire protocol and the documented storage
formats, not a C ABI (see `docs/decisions/0002-zig-rewrite.md`).
