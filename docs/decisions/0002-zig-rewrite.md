# Rewrite the reference implementation in Zig

Status: accepted, 2026-12-19.

## Context

The reference implementation of the Prism protocol was written in C23, built
with Meson, and used OpenSSL (`libcrypto`) for AEAD, X25519, SHA-256, HMAC and
HKDF. The project asked for a Zig rewrite that continues to implement
`prism-specification.md`.

Two properties of the old tree mattered for the rewrite:

1. The wire protocol and the documented storage formats are the compatibility
   contract, not the C API. The C API was already pre-1.0 and had just gone
   through a breaking 0.2 migration.
2. The C tests, the literal packet fixtures and the independent Python Noise
   verifier (`tests/fixtures/noise.json`) pin the behavior. They are the oracle
   for the port.

## Decision

Rewrite the implementation in Zig 0.17 with a Zig-native API, in place on the
same branch.

- **Language and build**: Zig with `build.zig`/`build.zig.zon`. No C headers,
  no exported C ABI, no Meson.
- **Crypto**: `std.crypto` instead of OpenSSL (AES-128/256-GCM,
  ChaCha20-Poly1305, SHA-256, HMAC, HKDF, X25519, constant-time compare and
  secure zeroization). The project keeps its own thin wrapper in
  `src/crypto.zig` so primitives and policy live in one place.
- **Structure**: one root module per layer (`src/prism.zig` facade; layers
  `p1`, `codec`, `pacing`, `media`, `session`, and the `prism-posix` platform
  adapter). Layer direction is enforced by review: lower layers never import
  higher ones, and only the platform adapter touches sockets, files or clocks.
- **API**: idiomatic Zig (error unions from the shared `Status` registry,
  slices, opaque handles with `create`/`destroy`, caller-supplied allocators
  and `std.Io`). Randomness and time come from the caller's `std.Io`; the
  protocol core never reads a clock or an RNG itself.
- **Tests**: full parity with the C suite before the C tree is removed:
  per-layer unit tests, literal P1/P2 framing fixtures, codec vectors,
  malformed-input cases, the UDP end-to-end lifecycle over real loopback
  sockets (`zig build test-integration`) and the Noise interop check against
  the unchanged `noise.json` through the unchanged Python verifier.
- **Toolchain**: Zig 0.17.1. API details were verified against the installed
  std sources rather than older documentation.

## Consequences

- Wire bytes, nonce layouts (including the Noise nonce byte order:
  little-endian counter for ChaCha20-Poly1305, big-endian for AES-GCM) and the
  pairing/identity storage formats are preserved. Interop is proven by the
  Python verifier, not asserted.
- Any C consumer must be rewritten or use its own bridge. This is deliberate:
  the project is a reference implementation, and no C ABI is promised.
- `std.crypto.random` was removed in Zig 0.17; all randomness flows through
  `std.Io`, which keeps the protocol logic testable with a deterministic Io.
- Sanitizer coverage differs from the C build. Zig's Debug build keeps runtime
  safety checks (bounds, overflow, undefined behavior traps) on in the test
  step; AddressSanitizer-style tooling is reported only when actually run.
- The Noise interop fixture remains the independent check for the handshake
  and key derivation; it is regenerated only after a reviewed deliberate
  compatibility change.
