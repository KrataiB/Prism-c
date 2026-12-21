# Contributing to Prism

Prism is a Rust reference implementation of the Prism protocol specified in
[`prism-specification.md`](prism-specification.md). Protocol behavior changes
must cite the relevant spec clause.

## Development setup

Requirements: Rust 1.100.1 or later (`rust-toolchain.toml` pins it), and CPython
3.11 or later for the Noise interoperability check. Its Python dependencies are
locked in `tools/requirements-dev.txt`.

```sh
cargo build --workspace --all-targets   # library, adapters, demo, benchmark, vector helper
cargo test --workspace --all-targets    # all unit and integration suites
cargo run -p prism-cli -- selftest --frames 4
cargo run --release -p prism-bench
```

The Noise interop check compares the Rust handshake against an independent
Python implementation using the checked-in fixture. From the repository root:

```sh
python3 -m venv target/interop-venv
PYTHON=target/interop-venv/bin/python
"$PYTHON" -m pip install --require-hashes --only-binary=:all: -r tools/requirements-dev.txt
cargo build -p noise-vector
"$PYTHON" tests/interop/verify_noise_interop.py target/debug/noise-vector tests/fixtures/noise.json
```

On Windows (Git Bash), use `py -3` to create the virtual environment and use
`target/interop-venv/Scripts/python.exe` and `target/debug/noise-vector.exe`.

## Code layout

| Path | Contents |
| :--- | :--- |
| `crates/prism/` | Public facade; re-exports the layer crates |
| `crates/prism-core/` | Shared values, wire registries, byte order, error types |
| `crates/prism-crypto/` | The only crate importing cryptographic primitives |
| `crates/prism-media/` | `p1`, `codec`, `pacing` and `media` (P2.1) |
| `crates/prism-session/` | P3 identity/pairing, Noise, negotiation, admission, control, lifecycle |
| `crates/prism-platform/` | UDP socket, key-file, clock and random adapters (the only OS surface) |
| `apps/prism-cli/` | Unified Prism CLI (`prism`) |
| `benchmarks/prism-bench/` | Micro-benchmarks |
| `tools/noise-vector/` | Noise vector helper consumed by the Python verifier |
| `tests/` | Interop verifier, fixtures and their documentation |
| `docs/api-contracts.md` | Public API contract |

Layer direction is `prism-core` -> `prism-crypto` -> `prism-media` ->
`prism-session` -> `prism-platform`. Lower layers never import higher ones; a
crate's `Cargo.toml` lists only workspace-pinned lower layers it uses.

## Style

- `rustfmt` is the formatter; CI runs `cargo fmt --all --check`.
- Clippy must pass with `-D warnings`; workspace lints live in the root
  `Cargo.toml`.
- Follow `rules/project.md`: English identifiers and comments, explicit errors
  from the shared `Status` registry, documented ownership and buffer lifetimes,
  bounded packet handling.
- Validate at trust boundaries: lengths against the datagram size before any
  write, magic and bounds before any state mutation (spec 5.4, 7.2, 10.2).
- Zeroize key material when its lifetime ends; never log keys or plaintext
  (spec 12.4).

## Tests

- New behavior gets a `#[cfg(test)] mod tests` block next to the code it covers.
  A bug fix starts with the failing case.
- Assert observable results with independent expected values (literal fixtures,
  the Python verifier), not private field layout.
- Cryptographic changes must keep the Noise interop output byte-identical
  against the independent implementation.
- Run `cargo test --workspace --all-targets` and the interop check before
  opening a pull request. A skipped or unexecuted suite is not passing evidence;
  report it as such.
- To match CI's debug loopback runs, append `-- --test-threads=1` to the
  workspace and JPEG XS test commands. Competing debug tests can exhaust the
  real-time receive budget without any network packet loss. On its disposable
  Linux runners, CI also permits the SDK's 4 MiB socket receive-buffer request
  via `net.core.rmem_max`; a lower host cap can drop RAW loopback packets.

### Test files and outputs

| What | Where to put it |
| :--- | :--- |
| Rust unit test | In a `#[cfg(test)]` module beside the implementation |
| Cargo integration test | In `tests/` inside the owning crate or application |
| Cross-language verifier | In the root `tests/interop/` |
| Reusable synthetic fixture | In the root `tests/fixtures/`, with its provenance and purpose in [the fixtures README](tests/fixtures/README.md) |
| Generated test files | In a per-run OS temporary directory (`tempfile.TemporaryDirectory` in Python, `std::env::temp_dir()` with a unique subdirectory in Rust). Clean up on exit. Use `$RUNNER_TEMP` for CI-only scratch files. |
| Local files kept for inspection | In a per-run subdirectory of the ignored `visual-test-out/` at the repository root |

From the repository root, give manual tools explicit paths such as
`"$run_dir/probe.sdp"` and redirect stdout and stderr to `"$run_dir/ffmpeg.log"`:

```sh
mkdir -p visual-test-out
run_dir=$(mktemp -d "$PWD/visual-test-out/manual.XXXXXX")
printf '%s\n' "$run_dir"
```

`tools/visual-test.sh` creates and prints its own `visual-test-out/loopback.XXXXXX/`
path for the received media, receiver log, and throwaway identities. Remove the
specific run directory after inspection. Keep private captures, real credentials,
and generated identities out of Git and CI artifacts.

## Commit and PR conventions

Conventional Commits, e.g. `fix(media): reject mismatched mtu_width before AEAD`.
Keep commits focused; a PR should describe the spec clause it implements or the
bug it fixes, and include test evidence.

## Security

Report vulnerabilities privately per [`SECURITY.md`](SECURITY.md).
