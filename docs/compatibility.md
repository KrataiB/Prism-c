# Compatibility

The Rust rewrite preserves the Prism wire protocol and storage formats. The C
API is gone: there is no C ABI, and the compatibility contract is the wire
protocol and documented storage formats. The specification remains at
`prism-specification.md`. Library versions and protocol versions are separate.

| Surface | Contract | Evidence |
| --- | --- | --- |
| P1 | Existing header, fragmentation, parity, exact-once completion, receiver semantics | `crates/prism-media/src/p1` tests and literal packet fixtures |
| P2.1 | Existing framing, profile IDs, media payloads, feedback and audio formats | `crates/prism-media/src/media` tests and literal framing fixture |
| Native codecs | L1/L2/L3/T3/T4 stream syntax and lossless pixels | Literal constant/predictor streams, mixed-mode and malformed-stream tests |
| P3 | Existing four Noise suites and derivation outputs | Independent Python verifier plus fixed synthetic fixture |
| Pairing | Text format v1 and public identifiers | `crates/prism-session` identity/pairing tests |
| Identity files | Exactly 32 raw private-key bytes | `crates/prism-platform/src/key_store.rs` |
| Rust API | New public surface under `crates/prism` | `api-contracts.md` |
| CLI | Identity uses mode-0600 key files (`prism identity`); vector emission is a workspace tool | `apps/prism-cli`, `tools/noise-vector` |

## Recorded baseline

The C implementation this tree replaced passed all six registered tests
(`p1`, `codec`, `p2`, `p3`, `udp_e2e`, `noise_interop`) in debug, release and
ASan+UBSan builds on macOS arm64 before the cut-over. Those were baseline
results for the C tree, not for this implementation.

The Rust workspace passes `cargo test --workspace --all-targets`, the Noise
interop check for all four suites against the unchanged fixture and verifier,
`cargo fmt --all --check` and `cargo clippy --workspace --all-targets -- -D
warnings` on macOS arm64 with Rust 1.100.1. The workspace also cross-checks
(`cargo check --workspace --all-targets`) for `x86_64-unknown-linux-gnu` and
`x86_64-pc-windows-msvc` from this machine. CI runs the full build and test
matrix on Ubuntu, macOS and Windows runners, plus bounded libFuzzer runs and a
nightly Miri job for the pure protocol crates; record the run URLs here when
they are first available. Linux and Windows execution evidence comes from CI,
not from this macOS machine. Memory safety is checked at compile time (the
workspace denies `unsafe_code`; the hardware FFI backends and the socket
adapter use per-item documented exceptions) and by the Miri/sanitizer jobs.

## Hardware codec backends

| Host | Backend | Evidence |
| --- | --- | --- |
| macOS | `VideoToolbox` | Real HEVC 4:2:2 10-bit round trip with PSNR checks; ffmpeg accepts H.264/HEVC access units |
| Windows | Media Foundation | CI (software H.264/HEVC MFTs are always present) |
| Linux | V4L2 M2M | CI skips when no `/dev/video*` codec device exists |
| Other | Fallback | Constructors return `VtError::Unsupported`; always compiles |

## Preservation

The implementation began on a rewrite branch after a separate, checksum-verified
snapshot of the existing working tree, including untracked source. No migration
step authorizes a commit, push, release, hook activation, or remote policy change.
