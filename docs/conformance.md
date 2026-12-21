# Conformance scope

This matrix records the implementation baseline. A passing local test
establishes its exercised cases, not every normative requirement in a clause.
Registry entries do not imply available codecs.

| Clauses | Implementation responsibility | Evidence and status |
| --- | --- | --- |
| 3.4, 5.1-5.5 | Frame arithmetic and P1 fragmentation/reassembly | `prism-media` `p1` boundary, loss, duplicate tests; literal packet fixtures |
| 6.1-6.4 | Profile metadata, geometry and IDR scheduling | `prism-media` `codec::geometry` tests; AVC/HEVC encoder/decoder integration absent |
| 6.6 | Five native lossless codecs | Round-trip, malformed-stream and literal compatibility tests; experimental codecs |
| 7.1-7.3 | P2 framing and feedback | `prism-media` `media::wire` packet and feedback tests; literal framing fixture |
| 7.4 | Audio framing/reassembly and lip-sync decision | `prism-media` `media::audio` tests; no Opus codec, jitter buffer or resampler |
| 7.5 | UDP MTU/DF behavior | `prism-platform` adapter sets `SO_RCVBUF`; DF behavior is not established by the adapter |
| 7.6-7.7 | Established-library packet protection and epoch integration | RustCrypto through `prism-crypto`; media/epoch tests |
| 7.8 | Four-frame ring, expiry, decode reporting | `prism-media` `media::receiver` covers order, duplicate and expiry paths |
| 7.9, 9.1-9.3 | Strip scheduling and caller-driven pacing | Sender and fake-clock pacer tests |
| 8.2 | Identity, pairing text and key persistence | Pairing tests; `key_store` no-overwrite path |
| 8.3-8.5, 8.8 | Four-suite Noise framing and media derivation | Independent Python verifier and fixed synthetic vectors |
| 8.6 | Cookie, cache and rate policy | `prism-session` `admission` tests |
| 8.7 | TLV negotiation | Round-trip and negotiation tests; capability claims limited to actual implementations |
| 8.9-8.10 | Control dispatch and lifecycle | Lifecycle tests cover retransmission bytes/backoff, confirmation and silence timeouts, output capacity, monotonic time, media confirmation, cached-response ownership/expiry, epoch rotation and close errors. Optional STATS returns unsupported. Complete DPLPMTUD is absent. |
| 8.11 | Deployment integration | Rust 1.100.1 macOS arm64: unit, UDP e2e, interop and format checks pass. Linux and Windows are cross-checked from macOS and run in the CI matrix. |

## Hardware codec adapter (`prism-hw`)

Optional; the software path never depends on it. All backends share one API and
one contract test suite (invalid configs, never-panic encode/decode).

| Backend | Status |
| --- | --- |
| macOS `VideoToolbox` | Executed here: HEVC Main 4:2:2 10-bit round trip with PSNR checks; ffmpeg independently decodes the H.264/HEVC access units |
| Windows Media Foundation | Compiles; runs in CI against the always-present software MFTs |
| Linux V4L2 M2M | Compiles; CI skips the hardware tests when no codec device exists |
| Other targets | Fallback constructors return `VtError::Unsupported` |
| 9.4-9.6 | Feedback-driven recovery/control | Receiver recovery tests; the demo reports repaired strips |
| 9.7 | Hybrid threading model | Not implemented; library remains caller-driven with no hidden threads |
| 11 | Profile conformance | No complete conformance-class certification claimed |
| Annexes A-I | Field/hardware/optical measurements | Specification reports are not measurements of this repository |

## Specification ambiguities retained explicitly

- Section 6.2 gives T3/T4 boundaries including odd rows (165, 313, 759, 907),
  while section 6.3 requires even row boundaries. Planar 4:2:2 has full vertical
  chroma resolution. The exact section 6.2 tables are kept; the contradictory
  even-row statement is not claimed to be satisfied simultaneously.
- Section 7.2's table has overlapping byte labels for packed strip/fragment/MTU
  fields. The diagram, field sizes and literal fixture place strip/fragment in
  bytes 16-17 and MTU width in bytes 18-19.

Record newly discovered conflicts here before changing a wire behavior.
