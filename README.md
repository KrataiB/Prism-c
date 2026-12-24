# Prism — low-latency video over IP

Prism is a Rust protocol and SDK for sending live video over a local network.
Its goal is to give developers building switchers, monitors and recorders an
**open-source alternative to NDI**. Prism uses its own UDP protocol. It cannot
send or receive NDI streams directly.

[SDK quickstart](crates/prism-sdk/src/lib.rs#L6-L34) · [Rust guide](docs/rust-sdk.txt) · [Compatibility](docs/compatibility.txt) · [Migration](docs/migration.txt)

## From capture to playback

A sender takes frames from your capture code and sends them to a receiver
that knows the sender's public key. Your application decides what to do when
packets arrive late. A multiview monitor can fill missing regions from the
previous picture. A recorder can discard incomplete frames and preserve the
original timestamps so gaps remain visible on the timeline.

The native lossless codec divides each 1920 × 1080 picture into nine horizontal
strips. The receiver can decode a complete strip while packets for other strips
are still in flight. XOR parity can repair packet loss within the limits of
the negotiated protection mode.

| Input | Rust interface | Use it for |
| --- | --- | --- |
| 8-bit planar 4:2:2 (`i422`) | `VideoFrame` | Separate Y, U and V planes |
| 8-bit 4:2:0 (`nv12`) | `FrameBuffer` | Luma and interleaved UV without planar conversion |
| Encoded video | `CodecKind::External` | Access units from a platform or third-party codec |
| PXV v1 recordings | `PxvReader` and `PxvWriter` | Reading and writing samples with 90 kHz timestamps |

## Build a sender and receiver

Start with the [runnable Rust example](crates/prism-sdk/src/lib.rs#L6-L34).
It binds a UDP receiver on an available loopback port, connects a sender and
compares the received frame against the source. It needs no camera or hardware
encoder. The [SDK guide](docs/rust-sdk.txt) covers Cargo setup, persistent
identities, LAN addresses, frame deadlines and recording.

This workspace ships libraries. Applications supply capture, display and user
controls. The optional `discovery` feature locates IPv4 sources and receivers over mDNS.
Use `Publisher` and `Subscription` for camera selection, shared encoding for
up to four unicast viewers per rendition, Tally, metadata and timed audio.
If your integration launches a Prism executable,
read the [migration guide](docs/migration.txt) before upgrading.

## Choose a crate

- [prism-sdk](crates/prism-sdk) owns UDP sessions and exposes the frame and recording APIs.
- [prism](crates/prism) exposes packet, codec and session primitives for custom event loops.
- [prism-platform](crates/prism-platform) provides sockets, clocks, randomness and key storage.
- [prism-hw](crates/prism-hw) adapts platform codecs on macOS, Windows and Linux. Available profiles depend on the device and driver.

## Performance and qualification

[Production qualification](docs/production.txt) describes the Native,
Studio JPEG XS, Live AVC/HEVC, preview and Efficient HEVC profiles and remaining
device tests. The [manual workflow](.github/workflows/qualification.yml)
compares stripped 1080p60 endpoints and exercises a dedicated LAN lab.

## Development status

Prism is under active development. [GitHub Actions](.github/workflows/ci.yml)
exercises debug and release builds on Linux, macOS and Windows. Separate
[interoperability tests](crates/prism-sdk/tests/mixed_revisions.rs) exchange
lossless video with v0.2.0 and compare the recordings byte for byte.
[Compatibility notes](docs/compatibility.txt) explain what these tests cover
and where you still need measurements on your own network.

[Contributing](CONTRIBUTING.md) · [Security](SECURITY.md) · [Releases](https://github.com/KrataiB/Prism-c/releases) · [MIT license](LICENSE)
