# Compatibility

The Rust rewrite preserves the Prism wire protocol and documented storage
formats. The Rust library exposes a Rust API. The legacy C ABI ended with
the C implementation. Library versions are independent of protocol versions.
[Prism specification](../prism-specification.md)

| Surface | Contract | Evidence |
| --- | --- | --- |
| P1 | Existing header, fragmentation, parity, exact-once completion, and receiver behavior | `crates/prism-media/src/p1` tests and literal packet fixtures |
| P2.1 | Existing framing, profile IDs, media payloads, feedback, and audio formats | `crates/prism-media/src/media` tests and literal framing fixture |
| Native codecs | L1/L2/L3/T3/T4 stream syntax and lossless pixels | Literal constant and predictor streams, mixed-mode tests, and malformed-stream tests |
| P3 | Existing four Noise suites and derivation outputs | Independent Python verifier and fixed synthetic fixture |
| Pairing | Text format v1 and public identifiers | `crates/prism-session` identity and pairing tests |
| Identity files | Exactly 32 raw private-key bytes | `crates/prism-platform/src/key_store.rs` |
| Rust API | Public API under `crates/prism` | [API contracts](api-contracts.md) |
| CLI | `prism identity` uses mode-0600 key files on Unix. The workspace includes a vector tool. | `apps/prism-cli` and `tools/noise-vector` |

## Recorded baseline

The C implementation passed six tests on macOS arm64 before the switch to Rust.
It passed `p1`, `codec`, `p2`, `p3`, `udp_e2e`, and `noise_interop` in debug,
release, and ASan+UBSan builds. These results describe the C implementation.

The Rust workspace passed its test suite, formatting check, and Clippy check
on macOS arm64 with Rust 1.100.1. The independent verifier matched the original
fixture for all four Noise suites. The host also cross-checked the workspace
for `x86_64-unknown-linux-gnu` and `x86_64-pc-windows-msvc`.

CI runs build and test jobs on Ubuntu, macOS, and Windows. It also runs
bounded libFuzzer tests and nightly Miri tests for the pure protocol crates.
Local release tests for the streaming rewrite ran in an arm64 Linux VM.
Local Windows verification covers compilation. Workspace lints deny
`unsafe_code` except at documented hardware and socket boundaries.
[Interop compatibility](interop-compatibility.md)

## Hardware codec backends

| Host | Backend | Evidence |
| --- | --- | --- |
| macOS | `VideoToolbox` | Hardware HEVC 4:2:2 round trips passed at 4K and 8K. The adaptive 1080p60 test decoded 10,800 pictures. |
| Windows | Media Foundation | The adapter and CLI passed cross-compilation. Runtime verification requires a Windows host. |
| Linux | V4L2 M2M | The adapter and conversion tests passed in a Linux VM. Hardware encode and decode require a `/dev/video*` codec device. |
| Other | Fallback | The fallback compiles. Its constructors return `VtError::Unsupported`. |

## Preservation

The rewrite started on a separate branch after a checksum check of a working
tree snapshot. The snapshot included untracked source. Follow the project
rules for actions that record or publish changes. [Project rules](../rules/project.md)
