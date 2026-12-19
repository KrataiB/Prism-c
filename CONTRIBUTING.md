# Contributing to Prism

Prism is a Zig reference implementation of the Prism protocol specified in
[`prism-specification.md`](prism-specification.md). Protocol behavior changes
must cite the relevant spec clause.

## Development setup

Requirements: Zig 0.17.1 or later, and Python 3 with `cryptography` for the
Noise interoperability check.

```sh
zig build              # library, POSIX adapter, demo CLI, benchmark, vector helper
zig build test         # all unit suites (one per layer, in-file test blocks)
zig build test-integration   # real loopback UDP end-to-end test
zig demo -- loopback --frames 4
zig bench
```

The Noise interop check compares the Zig handshake against an independent
Python implementation through the unchanged fixture:

```sh
zig build
python3 tests/interop/verify_noise_interop.py zig-out/bin/noise_vector tests/fixtures/noise.json
```

## Code layout

| Path | Contents |
| :--- | :--- |
| `src/prism.zig` | Public facade; the only library root |
| `src/types.zig`, `src/protocol.zig`, `src/bytes.zig` | Shared values, wire registries, byte order |
| `src/crypto.zig` | The only module importing `std.crypto` primitives |
| `src/p1/`, `src/codec/`, `src/pacing/` | Framing, lossless codecs, token bucket |
| `src/media/` | P2.1 wire, keys, receiver, sender, audio |
| `src/session/` | P3 identity, pairing, Noise, negotiation, admission, control, lifecycle |
| `src/platform/posix/` | UDP socket and key-file adapter (the only OS surface) |
| `apps/prism_demo.zig` | Demo CLI |
| `benchmarks/bench_prism.zig` | Micro-benchmarks |
| `tests/` | Integration, interop and support programs plus fixtures |
| `docs/specs/`, `docs/decisions/` | Design documents and ADRs |

Layer direction is `types`/`protocol`/`bytes` → `crypto` → `p1`, `codec`,
`pacing` → `media` → `session` → `platform/posix` → `apps`. Lower layers never
import higher ones.

## Style

- `zig fmt` is the formatter; CI runs `zig fmt --check src tests apps benchmarks build.zig`.
- Follow `rules/project.md`: English identifiers and comments, explicit error
  unions from the shared `Status` registry, documented ownership and buffer
  lifetimes, bounded packet handling.
- Validate at trust boundaries: lengths against the datagram size before any
  write, magic and bounds before any state mutation (spec 5.4, 7.2, 10.2).
- Zeroize key material at the same lifetime points the design specifies; never
  log keys or plaintext (spec 12.4).

## Tests

- New behavior gets a `test` block next to the code it covers. A bug fix
  starts with the failing case.
- Assert observable results with independent expected values (literal fixtures,
  the Python verifier), not private field layout.
- Cryptographic changes must keep the Noise interop output byte-identical
  against the independent implementation.
- Run `zig build test`, `zig build test-integration` and the interop check
  before opening a pull request. A skipped or unexecuted suite is not passing
  evidence; report it as such.

## Commit and PR conventions

Conventional Commits, e.g. `fix(media): reject mismatched mtu_width before AEAD`.
Keep commits focused; a PR should describe the spec clause it implements or
the bug it fixes, and include test evidence.

## Security

Report vulnerabilities privately per [`SECURITY.md`](SECURITY.md).
