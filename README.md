# Prism Protocol (Rust Reference Implementation)

Rust implementation of the **Prism** low-latency video transport
protocol specified in [`prism-specification.md`](prism-specification.md), using
RustCrypto instead of OpenSSL, Meson or C.

The native T4 codec carries lossless 8-bit 4:2:2 or opt-in NV12 4:2:0 at
1080p60. See the [getting started guide](docs/getting-started.md).

## Architecture

Layer direction is `prism-core` -> `prism-crypto` -> `prism-media` ->
`prism-session` -> `prism-platform`; lower layers never import higher ones and
Cargo enforces it per crate. The `prism` crate is the public facade with
flattened module paths (`prism::crypto::KeyPair`, `prism::session::Session`,
etc.).

- **Foundation (`prism-core`)** - shared status registry, wire constants and
  enums (`TryFrom<u8>`), byte-order helpers, `RandomSource`, `PeerAddr`, and
  unified error types.
- **Crypto (`prism-crypto`)** - the only crate importing cryptographic
  primitives (`aes-gcm` 0.11, `chacha20poly1305` 0.11, `sha2` 0.11, `hmac` 0.13,
  `hkdf` 0.13, `x25519-dalek` 3.0, `subtle`, `zeroize`), exposing cached
  `AeadKey` cipher schedules and `Sha256Hasher`.
- **P1 (`prism-media::p1`)** - 12-byte strip wire framing, strip-local XOR
  parity recovery, inline and direct-reassembly receiver.
- **Codec (`prism-media::codec`)** - 1080p nine-strip row tables,
  staggered IDR refresh, and lossless codecs **L1, L2, L3, T3, T4** split into
  `radix10`, `encode`, and `decode` modules with reusable T4 scratch storage.
- **P2.1 (`prism-media::media`)** - 24-byte media/control/feedback/audio
  framing, AES-128-GCM and ChaCha20-Poly1305 AEAD, the 4-frame sliding-window
  receiver with AEAD-before-state ordering, opaque epoch key schedule with
  cached per-epoch/direction cipher schedules, audio reassembly and lip sync,
  and the zero-alloc LPT strip scheduler.
- **Pacer (`prism-media::pacing`)** - integer nanosecond token-bucket pacer
  with exact fractional credit and caller-owned `PaceClock`.
- **P3 (`prism-session`)** - X25519 identity and fingerprints, six-digit
  pairing codes and zero-alloc pairing records, Noise rev 34 IK/IKpsk2 over all
  four suites, stateless HMAC cookies, rate limiting and a bounded duplicate
  cache, TLV negotiation, HKDF derivation into P2.1, the control plane and the
  session lifecycle state machine (`Drop`-zeroized).
- **Platform adapter (`prism-platform`)** - the only crate touching sockets,
  key files, clocks and OS randomness (UDP with truncation detection on every
  platform via `socket2`, atomic key files via `create_new`/`hard_link`/`rename`
  with mode 0600 on Unix, monotonic clock, `getrandom` 0.4). Builds and runs on
  macOS, Linux and Windows.
- **Hardware codec adapter (`prism-hw`, optional)** - one API
  (`VtEncoder`/`VtDecoder`, Annex B output) over `VideoToolbox` on macOS,
  Media Foundation on Windows and V4L2 M2M on Linux, with an `Unsupported`
  fallback on every other target so the workspace always builds.

## Build & Test

Requires Rust 1.100 or newer (pinned by `rust-toolchain.toml`) and Python 3
with `cryptography` (see `tools/requirements-dev.txt`) for the Noise interop
check.

```sh
cargo build --workspace --all-targets   # library, adapters, demo, bench, tools
cargo test --workspace --all-targets    # unit + integration suites
cargo fmt --all --check                 # formatting
cargo clippy --workspace --all-targets -- -D warnings
```

Noise interoperability (independent Python implementation against
`tests/fixtures/noise.json`):

```sh
cargo build -p noise-vector
python3 tests/interop/verify_noise_interop.py target/debug/noise-vector tests/fixtures/noise.json
```

The compatibility contract is the wire protocol and the documented storage
formats (see [`docs/api-contracts.md`](docs/api-contracts.md)).

## Live phone camera

Open a private HTTPS link on a phone connected to the same Wi-Fi and share the
camera to a local Prism SDK monitor. See [Phone camera demo](docs/phone-camera.md).
