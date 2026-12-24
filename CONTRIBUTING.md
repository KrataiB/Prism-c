# Contributing to Prism

Install [rustup](https://rustup.rs/). Cargo selects the [pinned toolchain](rust-toolchain.toml).
Use English for repository text, and escapes or documented fixtures for
non-English test inputs. Keep changes focused and use Conventional Commits.

## Where to work

| Responsibility | Crate |
| --- | --- |
| Shared IDs, types and errors | [prism-core](crates/prism-core/src) |
| RustCrypto adapters | [prism-crypto](crates/prism-crypto/src) |
| Codecs, packets, loss recovery and pacing | [prism-media](crates/prism-media/src) |
| Pairing, negotiation and session state | [prism-session](crates/prism-session/src) |
| Public protocol API | [prism](crates/prism/src) |
| Sockets, clocks, randomness and key storage | [prism-platform](crates/prism-platform/src) |
| Sender, receiver, frame buffers and PXV | [prism-sdk](crates/prism-sdk/src) |
| Platform codec adapters | [prism-hw](crates/prism-hw/src) |

Keep the first four crates independent of sockets, files and wall clocks.
The SDK combines `prism` with `prism-platform`, whose only workspace dependency
is `prism-core`. Hardware codecs use the SDK, not the reverse. Only `prism-hw`
uses a build script for platform SDK link paths.

## Compatibility and safety

Read the [current protocol registry](crates/prism-core/src/protocol.rs),
[compatibility notes](docs/compatibility.txt) and literal fixtures at the
target revision. The [v0.2.0 tree](https://github.com/KrataiB/Prism-c/tree/v0.2.0)
is a historical reference. Preserve wire IDs, markers, storage layouts
and external identifiers. Advertise only implemented, tested codecs. Update
callers, tests, fixtures, examples and the [migration guide](docs/migration.txt)
together for API changes. Record consequential design decisions in an English ADR.

- Check dimensions, lengths, enums, capacities and arithmetic before changing
  state or output. Bound packet processing and preallocate where possible.
- Use `Status` at protocol boundaries. Distinguish timeout, truncation, an empty
  datagram and payload. Document ownership, borrows, errors and thread affinity.
  Give mutable contexts one owner unless documented otherwise. Make I/O and
  threads explicit, release resources on construction failure and use `Option`
  for teardown when a handle may be absent.
- Restrict unsafe code to OS and FFI calls. Use a narrow lint exception and a
  `SAFETY` comment explaining the required invariant and why unsafe is needed.
- Use `prism-crypto`, not OpenSSL. Keep key schedules private, zeroize secrets
  and preserve existing identity files on failed writes or unintended replacement.
  Keep real keys, pairing records, plaintext secrets and private captures out of
  Git, logs and artifacts. [Report vulnerabilities privately](SECURITY.md).

## Tests

Write a regression test before a behavior change. Put unit tests beside the
implementation and integration tests in the owning crate's `tests/` directory.
Document synthetic inputs in the [fixture guide](tests/fixtures/README.txt).
Use independent expected values rather than generating them with the code under test.

Run tests and verification only in [GitHub Actions](.github/workflows/ci.yml).
Check the exact revision for formatting, Clippy, workspace tests, API links,
the SDK quickstart, the [two-viewer example](crates/prism-sdk/examples/studio.rs)
and interoperability. The macOS release job uses the pinned
[SVT-JPEG-XS decoder](tools/check-studio.sh) to compare every plane of each
Studio strip height. A missing dependency or skipped required suite is a
failure. Report hardware and runtime results only for paths exercised.
[Miri](.github/workflows/miri.yml) runs separately.

For performance or codec changes, follow the
[qualification guide](docs/production.txt). Record the workflow URL, exact
revision, mode, frame count, runner and every failed gate. Compare the same
inputs and settings. Keep quality, interoperability and throughput checks
independent. Physical LAN results require dedicated hosts.

The [SDK interop tests](crates/prism-sdk/tests/mixed_revisions.rs) exchange
i422 and NV12 with the pinned v0.2.0 executable in both directions. CI runs
these tests explicitly with `--ignored` and requires all four results. The
[independent Noise verifier](tests/interop/verify_noise_interop.py) uses
[locked Python dependencies](tools/requirements-dev.txt).

Use isolated, locked development tools. Builds must not install packages or
change global settings. Pin actions to verified SHAs, grant minimal permissions
and clean up per-run directories under `$RUNNER_TEMP`. Keep local visual
outputs under `visual-test-out/`.
