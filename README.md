# Prism — low-latency video over IP

Prism is a Rust protocol, command-line tool, and SDK for moving live video
between computers on a local network. The goal is to build an **open-source
alternative to NDI** for live production: send a feed from one machine, bring
it into a switcher on another, or record it without losing the original pixel
values.

Prism uses its own UDP protocol. It does not send or receive NDI streams.
For applications that already speak SRT or RTP, the H.264 bridge connects
Prism to OBS Studio, FFmpeg, and VLC without a Prism-specific plugin.

[Get started](docs/getting-started.txt) · [OBS and FFmpeg](docs/obs-ffmpeg.txt) · [Rust SDK](docs/rust-sdk.txt) · [Compatibility](docs/compatibility.txt)

## Choose a video path

| What you want to do | What to use |
| --- | --- |
| Preserve 8-bit video samples across the network | [Native lossless transport](docs/getting-started.txt) with planar 4:2:2 (`i422`) or 4:2:0 (`nv12`) |
| Move an existing H.264 feed between production tools | [SRT or RTP bridge](docs/obs-ffmpeg.txt) with FFmpeg stream copy |
| Preview a phone camera on a Mac | [Browser camera demo](docs/phone-camera.txt) over the same Wi-Fi network |
| Build a sender, receiver, or recorder in Rust | [SDK example](crates/prism-sdk/src/lib.rs) and [frame handling](docs/rust-sdk.txt) |

### Lossless video between two computers

The native lossless codec divides a 1920 × 1080 picture into nine horizontal
strips. Each strip can be decoded independently. With strip-level XOR repair,
the receiver can reconstruct one missing data packet in a strip when it has
the parity packet and the other data packets. If the frame deadline arrives
first, a preview application can reuse the missing regions from the previous
picture. A recorder can instead check whether the frame is complete.

For a 1080p60 workflow, pair the endpoints once, then send a test pattern
or a recording. PXV files store video samples and presentation timestamps.
Use `prism pack` to import a source, `prism info` to inspect a recording,
and `prism play` to watch it. Lossless transport preserves the samples you
send; converting a source to another pixel format can change them.

### OBS Studio, FFmpeg, and VLC

For example, a production computer can send H.264 from OBS over SRT to a
Prism ingest bridge. At the far end, an export bridge can deliver the same
encoded video over RTP to VLC. The bridges change the transport without
re-encoding the video.

```text
OBS Studio  -- SRT -->  Prism ingest  -- Prism/UDP -->  Prism export  -- RTP -->  VLC
```

The [bridge guide](docs/obs-ffmpeg.txt) covers both directions, including
listener settings, ports, and the SDP file for RTP playback.

## Try it on one machine

Install [Rust with rustup](https://rustup.rs/), then run:

```sh
git clone https://github.com/KrataiB/Prism-c.git
cd Prism-c
cargo run --locked --release -p prism-cli -- selftest --codec lossless --frames 4
```

## Send video over the LAN

[Install the CLI and pair the computers](docs/getting-started.txt) first.
The commands below use `camera` for the saved sender and `studio` for the
saved receiver. Start the receiver first, then replace `RECEIVER_IP` with
its LAN address on the sender.

```sh
# Receiver
prism recv --from camera --codec lossless --frames 60 --output received.pxv

# Sender
prism send --to studio --peer RECEIVER_IP:5290 --codec lossless --synthetic --frames 60
```

To find an advertised receiver by name, use `prism discover`. Discovery helps
locate a peer; it does not replace verifying the pairing code.

## Development status

Prism is under active development. The native lossless path targets 1080p.
Hardware H.264 and HEVC support depends on the OS, driver, and device. The
[compatibility notes](docs/compatibility.txt) distinguish recorded tests from
open field checks, including cross-host discovery and physical camera input.
They do not establish a latency or throughput guarantee for your network.

- [Rust SDK](docs/rust-sdk.txt) — ownership, frame buffers, deadlines, and pacing
- [Migration guide](docs/migration.txt) — CLI tokens and Rust names for existing users
- [Protocol specification, v0.2.0](https://github.com/KrataiB/Prism-c/blob/v0.2.0/prism-specification.md) — archived wire reference for that release
- [Contributing](CONTRIBUTING.md) · [Security](SECURITY.md) · [Releases](https://github.com/KrataiB/Prism-c/releases) · [MIT license](LICENSE)
