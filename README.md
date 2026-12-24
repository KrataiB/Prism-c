# Prism

Prism is a Rust SDK and UDP protocol for live video on a studio LAN. Build
a camera source, a switcher input, a multiview monitor or a recorder. Your
application supplies capture, playback, device clocks and the user interface.

**Status — evaluation on a controlled LAN.** The release criteria include
timing, image fidelity, recovery, multi-viewer operation and sustained runs
on physical devices. Several criteria are still open. See the
[qualification guide](docs/production.txt) before putting Prism on air.

Prism uses its own discovery records, session handshake and packet formats.
NDI is a workflow and performance reference. An NDI receiver cannot join
a Prism source directly.

## Try a local feed

Start with the [SDK quickstart](crates/prism-sdk/src/lib.rs). It pairs two
temporary identities, transfers a synthetic frame over loopback and checks
every byte. For a switcher integration, follow the
[two-viewer example](crates/prism-sdk/examples/studio.rs). It publishes one
JPEG XS picture and a matching block of audio, sends a camera label and
reads program and preview Tally from separate subscribers. Both examples
run in [GitHub Actions](.github/workflows/ci.yml) without camera hardware.

Use the [Rust guide](docs/rust-sdk.txt) for Cargo dependencies, source
selection, peer keys, frame ownership, timestamps and failure handling.
Read the [migration guide](docs/migration.txt) if you are moving from the
earlier applications or C interface.

## Choose a rendition

| Need | Path | Input and encoding |
| --- | --- | --- |
| Preserve every sample | Native | 1080p i422 or NV12 with lossless strip coding |
| Keep 4:2:2 on a limited link | Studio | 1080p60 i422 with nine independently coded JPEG XS strips |
| Send a lower-rate main feed | Live | 1080p60 NV12 with H.264 High or H.265 Main |
| Monitor without receiving the main feed | Preview | Separate 640 × 360p30 H.264 rendition |
| Use an existing encoder | External | One complete coded access unit per picture |

The Live and preview presets request hardware encoding. Probe the actual
device and inspect the resulting stream before advertising a profile.
For x264 and x265 integrations, the [codec tests](crates/prism-hw/tests/live_interop.rs)
show how to exchange Annex B access units and check an independent decode.
PXV v1 files store uncompressed samples and 90 kHz timestamps.

## Choose who connects

* **Receiver selects a source.** Use `Publisher` and `Subscription`.
  One publisher shares the encoded rendition among up to four unicast
  viewers. Give each viewer its own listener, verified identity and link
  budget. Use a second publisher for preview. Enable `discovery` for IPv4
  mDNS or configure addresses directly.
* **Source calls a known receiver.** Bind a `Receiver` and connect a
  `Sender`. This is the path covered by the Native
  [v0.2.0 compatibility tests](crates/prism-sdk/tests/mixed_revisions.rs).

## Library map

| Crate | Responsibility |
| --- | --- |
| [prism-sdk](crates/prism-sdk) | Sessions over UDP, frame buffers, subscriptions and PXV |
| [prism-hw](crates/prism-hw) | VideoToolbox, Media Foundation and V4L2 adapters |
| [prism](crates/prism) | Public protocol API for custom event loops |
| [prism-platform](crates/prism-platform) | Network, clocks, key storage, randomness and discovery |
| [prism-media](crates/prism-media) | Codecs, fragmentation, loss recovery and pacing |
| [prism-session](crates/prism-session) | Pairing, negotiation, handshake and rekey |
| [prism-crypto](crates/prism-crypto) | RustCrypto adapters |
| [prism-core](crates/prism-core) | Shared identifiers, layouts and errors |

## Deploy and evaluate

* Check [compatible peers and codecs](docs/compatibility.txt) and the
  [protocol and PXV layouts](docs/protocol.txt).
* Plan the link budget and rehearse failover with the
  [LAN operations guide](docs/operations.txt).
* Review the [qualification criteria](docs/production.txt) and
  [measured results](docs/measurements.txt), including failed trials.

[Contributing](CONTRIBUTING.md) · [Security](SECURITY.md) ·
[Releases](https://github.com/KrataiB/Prism-c/releases) · [MIT license](LICENSE)
