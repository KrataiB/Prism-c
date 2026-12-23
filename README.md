# Prism

<a name="prism-protocol-rust-reference-implementation"></a>

Prism is a set of Rust tools for live video production and monitoring on a
local network. A source computer can send a live feed to a second workstation
so an operator can watch it or save a recording while the source keeps running.

The goal is to make that setup easy to start and check, with a short delay
between sending a picture and seeing it at the other end. The first test uses
a generated pattern so you can tell whether video arrived before adding your
own footage. Use the lossless video mode when you need to preserve the source
picture, or connect an existing OBS Studio or FFmpeg workflow through the bridge.

## Try it on one machine

Install [Rust through rustup](https://rustup.rs/) and use a GitHub account
with access to this repository. Clone the source and run the local test.

```sh
git clone https://github.com/KrataiB/Prism-c.git
cd Prism-c
cargo run --locked --release -p prism-cli -- selftest --codec t4 --frames 4
```

Look for `Prism selftest [PASS]` and `4/4 complete`. The test sends four
generated frames over loopback and compares the received pixels with the
source. Rust is enough to run it.

For a versioned source archive, see [Releases](https://github.com/KrataiB/Prism-c/releases).

<a name="live-phone-camera"></a>

## Use Prism

- [Send video between two computers](docs/getting-started.md). Start with a test pattern, then send a video file.
- [Connect OBS or FFmpeg](docs/bridge.md). Use SRT or RTP for H.264 video.
- [Try the phone camera demo](docs/phone-camera.md). Open a camera link on the phone and watch the preview on a Mac.

Start with wired IPv4 for computer-to-computer streaming. See
[what has been tested](docs/interop-compatibility.md) for platform results and
open field checks.

<a name="architecture"></a>
<a name="build--test"></a>

## Project references

- [Rust API contracts](docs/api-contracts.md) and [SDK migration guide](docs/adaptive-video-migration.md)
- [Protocol specification](prism-specification.md), [compatibility](docs/compatibility.md), and [conformance scope](docs/conformance.md)
- [Contributing](CONTRIBUTING.md), [security reporting](SECURITY.md), and [license](LICENSE)
