# SDK video transport migration

- Calls to `Receiver::recv_frame(0)` can return `None` while a picture is still
  assembling. Use `set_frame_policy` to set the display budget and opt into
  retaining previous pixels in missing regions. Use `expire_before` to discard
  older picture IDs explicitly. Read timeouts are independent of display deadlines.
- With an external H.264 or HEVC decoder, call `report_decode` synchronously after
  each unit, including on decode errors. The SDK sends recovery feedback at that
  point. Return the unit with `recycle_access_unit` when reusing the receive buffer.
- Call `Sender::prepare_access_unit` before external encoding to collect pending
  IDR requests. With rate control enabled, read `rate_recommendation` after this
  call and apply the bitrate before encoding. Query `max_access_unit_bytes` as
  the negotiated MTU and base FEC mode can constrain the encoder output.
  Adaptive senders use the base repair mode for pictures that exceed the
  stronger mode's capacity. A rejected oversized access unit
  leaves the transport frame ID available. If the encoder advanced its prediction
  chain, encode an IDR for recovery before resuming inter pictures.
- `Sender::set_pacing_mbps` changes pacing within the configured and negotiated
  ceiling. With rate control enabled the controller sets the active rate during
  feedback polling. Each session has independent settings and telemetry.
- Adaptive external IDRs may temporarily use pacing headroom within the
  configured and negotiated ceiling. `active_pacing_mbps` reports the current
  pacing rate and `last_access_unit_pacing_mbps` reports the rate used for the
  previous external access unit. Non-IDR pictures use the steady pace.
- Use `FrameBuffer` for tightly packed NV12, P010, P210 or planar 4:2:2. On macOS,
  use `encode_buffer` for the profile's bi-planar input, `encode_surface` for a
  borrowed native surface and `decode_pixel_buffer` for native output. Existing
  `VideoFrame` APIs continue to carry 8-bit planar 4:2:2.
- Linux and Windows expose 8-bit NV12 with `HwProfile::HevcMain` and the CLI
  option `--codec hevc`. Their NV12 adapters report unsupported for the two
  10-bit HEVC profiles. Use matching codec and pixel format on both peers.
