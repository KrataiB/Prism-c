# Compatibility fixtures

All inputs are synthetic and public. The fixtures check compatibility.
They use synthetic identities and test media instead of operational identities,
private captures, or user media. Full conformance and cryptographic security
analysis are outside the scope of these checks.

## Wire and codec fixtures

The `prism-media` tests include literal vectors for
[P1 packets](../../crates/prism-media/src/p1/wire.rs),
[P2 packets](../../crates/prism-media/src/media/wire.rs), and the
[lossless codecs](../../crates/prism-media/src/codec/lossless/mod.rs).
See sections 5.1–5.3, 7.1–7.2, and 6.6 of the
[Prism specification](../../prism-specification.md).

The P1 single-fragment payload is `10 20 30 40`. The two-fragment parity case
has 1,391 bytes. Byte 0 is `35` and byte 1,390 is `62`. All other bytes are
zero. The first parity byte is `57`. The P2 example uses the last byte
of that strip and distinct multibyte fields to check byte order and field packing.

The codec tests include five 15-byte vectors from section 6.6. Each strip has
128 columns, two rows, strip ID 2, and constant Y=40, U=50, V=60. Each block
in the first row uses tag 1. Each block in the second row uses predictor tag 0.
The test compares encoder output and decodes the literal stream. Other tests
exercise mixed modes, malformed streams, and vertical decimal runs.

## Noise and pairing fixtures

`noise.json` stores the independent Python verifier's outputs for suites 1
through 4. Each 32-byte test seed uses consecutive bytes. The seeds start at
hexadecimal `10`, `30`, `50`, `70`, and `90`. Use the synthetic derived keys
only in tests. The verifier compares Rust outputs with independent calculations.
The fixture detects unintended changes to the inputs or reference implementation.
If a scanner reports these test values, limit any exception to this exact fixture.

`pairing-v1.txt` stores a P3 pairing record with a six-digit confirmation code.
The synthetic public keys contain repeated bytes `0x22` and `0x33`, respectively.
The record omits the PSK. Run the same `prism` pairing storage test against the
reference and candidate.

## Run the checks

Use the [GitHub Actions CI workflow](../../.github/workflows/ci.yml) for these checks.
The workspace test job covers the literal packet and codec fixtures. The Noise
interop job builds the vector tool and runs this verifier with the locked Python dependencies:

```sh
python3 tests/interop/verify_noise_interop.py target/debug/noise-vector tests/fixtures/noise.json
```

Regenerate `noise.json` only after you review a deliberate compatibility change.
Serialize `{str(i): run_ref(i) for i in (1, 2, 3, 4)}` as sorted, indented JSON.
Preserve the fixtures when you diagnose a failing test.
