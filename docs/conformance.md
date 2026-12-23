# Conformance scope

Use this matrix to find the implementation and evidence for a clause in the
[Prism specification](../prism-specification.md). Each result applies to the cases
it exercised. See [interop compatibility](interop-compatibility.md) for recorded runs.

| Clauses | Implementation responsibility | Evidence and status |
| --- | --- | --- |
| 3.4, 5.1-5.5 | Frame arithmetic and P1 fragmentation/reassembly | `prism-media` `p1` boundary, loss, duplicate tests; literal packet fixtures |
| 6.1-6.4 | Profile metadata, geometry and IDR scheduling | `prism-media` `codec::geometry` tests. See the separate hardware adapter table for AVC/HEVC coverage. |
| 6.6 | Five native lossless codecs | Round-trip, malformed-stream and literal compatibility tests; experimental codecs |
| 7.1-7.3 | P2 framing and feedback | `prism-media` `media::wire` packet and feedback tests; literal framing fixture |
| 7.4 | Audio framing/reassembly and lip-sync decision | `prism-media` `media::audio` tests; no Opus codec, jitter buffer or resampler |
| 7.5 | UDP MTU and fragmentation | The UDP adapter requests `SO_RCVBUF` and sets IPv4 Don't Fragment on Unix and Windows. It sets the IPv6 option on Unix. Windows IPv6 relies on the sender's width bound. Tests cover loopback and message-too-large error mapping. Routed-path behavior still needs field testing. |
| 7.6-7.7 | Established-library packet protection and epoch integration | RustCrypto through `prism-crypto`; media/epoch tests |
| 7.8 | Four-frame ring, expiry, decode reporting | `prism-media` `media::receiver` covers order, duplicate and expiry paths |
| 7.9, 9.1-9.3 | Strip scheduling and caller-driven pacing | Sender and fake-clock pacer tests |
| 8.2 | Identity, pairing text and key persistence | Pairing tests; `key_store` no-overwrite path |
| 8.3-8.5, 8.8 | Four-suite Noise framing and media derivation | Independent Python verifier and fixed synthetic vectors |
| 8.6 | Cookie, cache and rate policy | `prism-session` `admission` tests |
| 8.7 | TLV negotiation | Round-trip and negotiation tests; capability claims limited to actual implementations |
| 8.9-8.10 | Control dispatch and lifecycle | Tests cover retransmission, timeouts, confirmation, cached responses, epoch rotation, close errors, and matching MTU probe acknowledgments. Optional STATS returns unsupported. Full path MTU discovery remains open. |
| 8.11 | Deployment integration | See the [CI and interop results](interop-compatibility.md#what-has-been-checked). |
| 9.4-9.6 | Feedback-driven recovery/control | Receiver recovery tests. The demo reports repaired strips. |
| 9.7 | Hybrid threading model | The library runs on caller-owned threads. |
| 11 | Profile conformance | Full conformance remains unverified. |
| Annexes A-I | Field, hardware, and optical measurements | The specification records the measurement context. |

## Hardware codec adapter (`prism-hw`)

This optional adapter exposes one API across backends. The shared tests exercise
invalid configurations and encode/decode error handling.

| Backend | Status |
| --- | --- |
| macOS `VideoToolbox` | Recorded HEVC Main 4:2:2 10-bit round trips with PSNR checks and independent FFmpeg decoding of H.264 and HEVC. |
| Windows Media Foundation | The CI suite exercises available software transforms. |
| Linux V4L2 M2M | CI covers adapter and format conversion tests. Hardware tests require a compatible codec device. |
| Other targets | Fallback constructors return `VtError::Unsupported` |

## Specification ambiguities retained explicitly

- Section 6.2 gives T3/T4 boundaries including odd rows (165, 313, 759, 907),
  while section 6.3 requires even row boundaries. Planar 4:2:2 has full vertical
  chroma resolution. The exact section 6.2 tables are kept; the contradictory
  even-row statement is not claimed to be satisfied simultaneously.
- Section 7.2's table has overlapping byte labels for packed strip/fragment/MTU
  fields. The diagram, field sizes and literal fixture place strip/fragment in
  bytes 16-17 and MTU width in bytes 18-19.

Record newly discovered conflicts here before changing a wire behavior.
