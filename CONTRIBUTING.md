# Contributing to Prism

Prism is a Rust reference implementation of the Prism protocol. Cite the
applicable specification section when you change protocol behavior.
[Prism specification](prism-specification.md)

## Development setup

Use Rust 1.100.1 or later. The file `rust-toolchain.toml` pins the version.
Use CPython 3.11 or later for the Noise interoperability check.
`tools/requirements-dev.txt` locks the Python dependencies.

Run project verification in GitHub Actions. The commands below are for runner
execution from the repository root. [Project rules](rules/project.md#tests-and-tooling)

```sh
cargo build --workspace --all-targets
cargo test --workspace --all-targets
cargo run -p prism-cli -- selftest --frames 4
cargo run --release -p prism-bench
```

The Noise verifier checks the Rust handshake against an independent Python
implementation and the checked-in fixture. The CI job runs the equivalent of
these commands from the repository root.

```sh
python3 -m venv target/interop-venv
PYTHON=target/interop-venv/bin/python
"$PYTHON" -m pip install --require-hashes --only-binary=:all: -r tools/requirements-dev.txt
cargo build -p noise-vector
"$PYTHON" tests/interop/verify_noise_interop.py target/debug/noise-vector tests/fixtures/noise.json
```

On Windows with Git Bash, use `py -3` to create the virtual environment.
Use `target/interop-venv/Scripts/python.exe` for the interpreter.
Use `target/debug/noise-vector.exe` for the vector tool.

For changes to transport or storage, run a test between revisions.

1. Build a release CLI for the reference revision with the pinned toolchain.
2. Build a release CLI for the candidate revision with the same toolchain.
3. Run the mixed-revision test.

```sh
python3 -B tests/interop/verify_mixed_revisions.py /path/to/reference/prism target/release/prism
```

The test exchanges both T4 layouts in both directions. Each build uses identity
files and peer aliases that the other build writes. [Compatibility results](docs/interop-compatibility.md) · [Performance procedure](docs/performance.md)

## Code layout

| Path | Contents |
| :--- | :--- |
| `crates/prism/` | Public facade that re-exports the layer crates |
| `crates/prism-core/` | Shared values, wire registries, byte order, and error types |
| `crates/prism-crypto/` | The only crate that imports cryptographic primitives |
| `crates/prism-media/` | `p1`, `codec`, `pacing`, and `media` (P2.1) |
| `crates/prism-session/` | P3 identity, pairing, Noise, negotiation, admission, control, and lifecycle |
| `crates/prism-platform/` | UDP, key files, clock, and random adapters for the operating system |
| `apps/prism-cli/` | The `prism` CLI |
| `benchmarks/prism-bench/` | Microbenchmarks |
| `tools/noise-vector/` | Vector tool for the Python verifier |
| `tests/` | Interop verifier, fixtures, and fixture documentation |
| `docs/api-contracts.md` | Public API contract |

The layer order is `prism-core` → `prism-crypto` → `prism-media` →
`prism-session` → `prism-platform`. Import dependencies only from earlier
layers. In each `Cargo.toml`, list only the workspace-pinned dependencies
that the crate uses.

## Style

- Format Rust with `rustfmt`. CI runs `cargo fmt --all --check`.
- CI runs Clippy with `-D warnings`. The root `Cargo.toml` defines the workspace lints.
- Use English in identifiers and comments. Use the errors in the `Status` registry.
- Document ownership and buffer lifetimes. Keep packet processing bounded.
- Check lengths against the datagram size before you write output.
- Check magic bytes and bounds before you change state. See specification sections 5.4, 7.2, and 10.2.
- Zeroize key material at the end of its lifetime. Keep keys and plaintext out of logs. See specification section 12.4.

## Tests

- Add a `#[cfg(test)] mod tests` block beside the implementation for new behavior.
- For a bug fix, first write a test that fails.
- Assert observable results with independent expected values. Use literal fixtures or the Python verifier where applicable.
- Preserve byte-for-byte agreement with the independent Noise verifier when you change cryptographic implementation code.
- Verify workspace tests and interoperability checks in the GitHub Actions run
  for the commit on `main`.
- The full Miri suite runs nightly in the [Miri workflow](.github/workflows/miri.yml).
  Run that workflow manually on `main` when a change needs immediate Miri results.
- Report skipped tests and tests that did not run separately from passing tests.

CI appends `-- --test-threads=1` to the workspace and JPEG XS debug test commands.
Concurrent debug tests can exhaust the receive budget with zero network packet
loss. On disposable Linux runners, CI uses `net.core.rmem_max` to permit the
SDK's 4 MiB socket receive buffer. A lower limit can cause packet loss in RAW
loopback tests.

### Test files and outputs

| What | Location |
| :--- | :--- |
| Rust unit test | In a `#[cfg(test)]` module beside the implementation |
| Cargo integration test | In `tests/` inside the owning crate or application |
| Cross-language verifier | In the root `tests/interop/` |
| Reusable synthetic fixture | In `tests/fixtures/`. Document its source and use in [the fixtures README](tests/fixtures/README.md). |
| Generated test files | In a unique OS temporary directory for each run. Use `tempfile.TemporaryDirectory` in Python or a unique subdirectory of `std::env::temp_dir()` in Rust. Delete it on exit. Use `$RUNNER_TEMP` for CI-only files. |
| Local files for inspection | In a new subdirectory of the ignored `visual-test-out/` for each run. |

Create an output directory from the repository root. Give each command an
explicit output path such as `"$run_dir/probe.sdp"`. Send stdout and stderr to
an explicit log path such as `"$run_dir/ffmpeg.log"`.

```sh
mkdir -p visual-test-out
run_dir=$(mktemp -d "$PWD/visual-test-out/manual.XXXXXX")
printf '%s\n' "$run_dir"
```

`tools/visual-test.sh` creates and prints a `visual-test-out/loopback.XXXXXX/`
path. It stores the received media, receiver log, and synthetic identities
there. Delete that run directory after inspection. Keep private captures,
real credentials, and generated identities out of Git and CI artifacts.

## Commits

Use Conventional Commits. For example, use `fix(media): reject mismatched mtu_width before AEAD`.
Work on `main`. Keep each commit focused and describe the specification section
or bug in the commit message. Verify the published commit in GitHub Actions.
[Project rules](rules/project.md#git-publication-and-completion)

## Security

Report vulnerabilities privately. [Security policy](SECURITY.md)
