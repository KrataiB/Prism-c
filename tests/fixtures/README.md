# Compatibility fixtures

All inputs are synthetic and public. No fixture contains an operational identity,
private capture, or user media. These are compatibility checks, not a claim of
complete conformance or cryptographic security analysis.

The fixture tests in `prism-media` (`p1/wire.rs`, `media/wire.rs` and
`codec/lossless.rs`) contain literal P1 and P2 packet bytes derived from
sections 5.1-5.3 and 7.1-7.2 of `prism-specification.md`. The P1 single-fragment payload
is `10 20 30 40`. The two-fragment parity case has length 1391, byte zero `35`,
byte 1390 `62`, and all remaining bytes zero: its first parity byte is `57`.
The P2 example is the trailing byte of that strip, with distinct multibyte fields
to detect endianness and bit-field packing changes.

The same test contains five 15-byte codec vectors derived from section 6.6:
128 columns, two rows, strip ID 2, constant Y=40, U=50, V=60. Each first-row
block uses tag 1; second-row blocks use predictor tag 0. The test both compares
encoder output and decodes the literal stream. Existing codec tests separately
exercise mixed modes, malformed streams, and vertical decimal runs.

`noise.json` freezes the independent Python verifier's functional outputs for
suites 1 through 4. Its fixed 32-byte test seeds are consecutive bytes starting
at `10`, `30`, `50`, `70`, and `90` hexadecimal, as documented in the verifier.
These include synthetic derived keys and must never be used outside tests.
The verifier compares the Rust implementation against independent calculations;
the stored fixture additionally detects unintended changes to those inputs or
the reference implementation. Only this exact fixture qualifies for a scanner
exception if a scanner reports these synthetic values.

Run `cargo test --workspace --all-targets` for the literal packet/codec fixtures
and the interop check (`cargo build -p noise-vector` then
`python3 tests/interop/verify_noise_interop.py target/debug/noise-vector tests/fixtures/noise.json`)
for `noise.json`. Regenerate
`noise.json` only after reviewing a deliberate compatibility change, by serializing
`{str(i): run_ref(i) for i in (1, 2, 3, 4)}` from the independent verifier as sorted,
indented JSON. Never regenerate fixtures merely to make a failing test pass.
