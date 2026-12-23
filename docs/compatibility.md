# Compatibility

The Rust implementation uses the Prism wire protocol and documented storage formats. The Rust API replaces the legacy C ABI. Install and use the Rust CLI from the [getting-started guide](getting-started.md).

| If you are updating | What to use |
| --- | --- |
| A Prism sender or receiver | Use matching codec, pixel format, and frame rate. See the [mixed-revision results](interop-compatibility.md#streaming-rewrite-results) for the two tested T4 layouts. |
| A saved pairing, identity, or PXV recording | See [mixed-revision storage and T4](interop-compatibility.md#streaming-rewrite-results) for the tested files and revisions. |
| A Rust integration | Use the [API contracts](api-contracts.md) and the [SDK migration guide](adaptive-video-migration.md). |
| A separate implementation | Use the [wire specification](../prism-specification.md), [conformance scope](conformance.md), and [test fixtures](../tests/fixtures/README.md). |

## Recorded baseline

See [interop compatibility](interop-compatibility.md) for the tested revisions,
network setups, and open field checks.

## Hardware codec backends

| Host | Backend | What the recorded tests cover |
| --- | --- | --- |
| macOS | VideoToolbox | Hardware HEVC 4:2:2 round trips at 4K and 8K. These are adapter tests. |
| Windows | Media Foundation | The CI suite exercises available software transforms. |
| Linux | V4L2 M2M | Adapter and format conversion tests. Hardware encode and decode need a compatible video device. |
| Other hosts | Fallback | The adapter reports that encoding and decoding are unsupported. |

## Preservation

Before changing storage or the wire format, compare the old and new builds as described in [Contributing](../CONTRIBUTING.md#tests). Record the effect on existing files and peers.
