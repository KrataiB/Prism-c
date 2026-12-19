# Migration to 0.2 (Zig)

This is an API-breaking pre-1.0 migration. The wire protocol and documented
storage formats are unchanged; the implementation moved from C23 to Zig. There
is no C ABI: the compatibility contract is the wire protocol and the storage
formats, not the C headers. See
[`decisions/0002-zig-rewrite.md`](decisions/0002-zig-rewrite.md).

## Build and source paths

`build.zig` owns all build definitions; there is no Meson or Make layer. Run
`zig build` for the library, POSIX adapter, demo, benchmark and vector helper,
`zig build test` for the unit suites and `zig build test-integration` for the
real-socket test. Development tools are installed explicitly in an isolated
environment; builds do not install packages.

Sources live under `src/`, one directory per layer (`p1`, `codec`, `pacing`,
`media`, `session`, `platform/posix`), with `src/prism.zig` as the only public
library root. Tests are in-file `test` blocks plus `tests/integration`,
`tests/interop` and `tests/support`.

## From the C API

| Old C pattern | Zig replacement |
| --- | --- |
| `prism_p1_rx_create` / `prism_p1_rx_destroy` | `p1.Receiver.create` / `deinit` |
| `prism_p2_rx_create` / `prism_p2_rx_destroy` | `media.receiver.create` / `destroy` (accepts null) |
| `prism_p2_audio_rx_*` | `media.audio` context |
| `prism_admission_create` / `prism_admission_destroy` | `admission.Admission.create` / `destroy` |
| `prism_session_create` / `prism_session_destroy` | `session.Session.create` / `zeroize` |
| `prism_session_get_state` / `_get_agreed` | `Session.getState` / `getAgreed` |
| `prism_session_get_media` | `Session.getMedia` (borrowed `*MediaContext`) |
| `prism_session_rotate_epoch` | `control.rotateEpoch` |
| `prism_media_get_info` | `keys.getInfo` |
| `prism_udp_*` / `prism_make_sockaddr_*` | `posix.udp.Socket` / `udp.Address` |
| `prism_identity_generate` / `_zeroize` | `identity.generateKeypair(io)` / `zeroizeKeypair` |
| `prism_identity_fingerprint` | `identity.fingerprint` |
| `prism_pairing_code` | `identity.pairingCode` |
| `prism_monotonic_ns` | `udp.monotonicNs(io)` |
| `prism_demo keygen` printing a private key | `prism_demo keygen` prints public output plus the private key only as an explicit provisioning value; use `key_store.save` for a protected file |

Statuses become the shared `Status` error set in `types.zig`; the numeric wire
values (`statusValue`) are unchanged, including the distinct `P2_Old`,
`P2_Dup` and `P2_Stale` outcomes.

## Behavioral notes kept from 0.2

- `sendFrame` requires exactly one valid entry for every configured strip and
  rejects the whole input before emitting a packet; `sendStrip` remains
  available for individual strips.
- Drive `Session.tick` from the application loop and send each returned packet.
  It handles retransmissions, keepalives, confirmation and silence timeouts,
  epoch rotation, and rekey requests. Report receive activity and successful
  sends through `noteActivity`.
- `control.onMedia` can verify the first media packet as confirmation when
  HELLO_CONFIRM was lost; dispatch the packet to the media receiver afterward.
- Use nondecreasing timestamps, including ticks that produce no packet.
- The borrowed media context survives rekey, but the session ID changes.
  Recreate video receivers with the new ID and resume with a complete frame.
- An admission handle must outlive every responder session using it. Route
  repeated HELLO_INIT packets to the original session; another handle for an
  existing cached exchange returns `error.State`.
- CLOSE is best-effort: an output-capacity error is returned after the keys
  are erased.
- Pairing format rejects unterminated or multiline names; pairing parse takes
  text without a trailing NUL and clears its output on failure.

## Removed surfaces

The installed C headers (`prism/prism.h`, `prism/transport.h`, …), OpenSSL
linkage, Meson options and the `noise_vector` demo subcommand are gone. Noise
vector emission is the test-support program `tests/support/noise_vector.zig`
(`zig build noise-vector -- <1..4>`), consumed by the unchanged Python
verifier. Randomness comes from the caller's `std.Io` (Zig 0.17 has no
process-global CSPRNG), so every API that needs it takes `io` explicitly.
