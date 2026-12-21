# Contributing to Prism

Prism is a Rust reference implementation of the Prism protocol specified in
[`prism-specification.md`](prism-specification.md). Protocol behavior changes
must cite the relevant spec clause.

## Development setup

Requirements: Rust 1.100.1 or later (`rust-toolchain.toml` pins it), and Python
3 with `cryptography` (locked in `tools/requirements-dev.txt`) for the Noise
interoperability check.

```sh
cargo build --workspace --all-targets   # library, adapters, demo, benchmark, vector helper
cargo test --workspace --all-targets    # all unit and integration suites
cargo run -p prism-cli -- selftest --frames 4
cargo run --release -p prism-bench
```

The Noise interop check compares the Rust handshake against an independent
Python implementation through the unchanged fixture:

```sh
cargo build -p noise-vector
python3 tests/interop/verify_noise_interop.py target/debug/noise-vector tests/fixtures/noise.json
```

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

## Commit and PR conventions

Conventional Commits, e.g. `fix(media): reject mismatched mtu_width before AEAD`.
Keep commits focused; a PR should describe the spec clause it implements or the
bug it fixes, and include test evidence.

## Security

Report vulnerabilities privately per [`SECURITY.md`](SECURITY.md).
