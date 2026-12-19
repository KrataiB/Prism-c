# Compatibility

The Zig rewrite preserves the Prism wire protocol and storage formats. The C
API is gone: there is no C ABI, and the compatibility contract is the wire
protocol and documented storage formats. The specification remains at
`prism-specification.md`. Library versions and protocol versions are separate.

| Surface | Contract | Evidence |
| --- | --- | --- |
| P1 | Existing header, fragmentation, parity, exact-once completion, receiver semantics | `src/p1` tests and literal packet fixtures |
| P2.1 | Existing framing, profile IDs, media payloads, feedback and audio formats | `src/media` tests and literal framing fixture |
| Native codecs | L1/L2/L3/T3/T4 stream syntax and lossless pixels | Literal constant/predictor streams, mixed-mode and malformed-stream tests |
| P3 | Existing four Noise suites and derivation outputs | Independent Python verifier plus fixed synthetic fixture |
| Pairing | Text format v1 and public identifiers | `src/session` identity/pairing tests |
| Identity files | Exactly 32 raw private-key bytes | `src/platform/posix/key_store.zig` |
| Zig API | New public surface under `src/prism.zig` | `migration.md` |
| CLI | Key generation prints public output and the private value; vector emission is test-only | `apps/prism_demo.zig` |

## Recorded baseline

The C implementation this tree replaced passed all six registered tests
(`p1`, `codec`, `p2`, `p3`, `udp_e2e`, `noise_interop`) in debug, release and
ASan+UBSan builds on macOS arm64 before the cut-over. Those were baseline
results for the C tree, not for the Zig implementation.

The Zig suite currently passes `zig build test` (155 unit tests),
`zig build test-integration` (1 real-socket UDP test), the Noise interop check
for all four suites against the unchanged fixture and verifier, and
`zig fmt --check` on macOS arm64 with Zig 0.17.1. Linux execution is configured
in CI but has not been run from this machine. Zig 0.17 exposes no ASan/TSan
build flag, so sanitizer coverage differs from the C baseline; Debug builds
run with Zig's runtime safety checks instead.

## Preservation

The implementation began on a rewrite branch after a separate, checksum-verified
snapshot of the existing working tree, including untracked source. No migration
step authorizes a commit, push, release, hook activation, or remote policy change.
