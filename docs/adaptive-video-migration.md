# SDK video transport migration

Use these steps when updating code that receives frames or drives an external
encoder or decoder. See [API contracts](api-contracts.md) for ownership and timeouts.

## Receive a picture

- Use `Receiver::recv_frame(0)` to poll without waiting. `Ok(None)` means
  there is no displayable picture on that call. For native T4 NV12, use
  `recv_frame_buffer(0)`.
- Use `set_frame_policy` to set the display budget. Select `HoldPrevious` to retain previous pixels in missing regions.
- Use `expire_before` to discard older picture IDs. The read timeout and display deadline are independent.

## Decode an external access unit

1. Attempt to decode the H.264 or HEVC access unit.
2. Call `finish_access_unit(unit, decoded)` before the next receive call.

The SDK recycles the owned payload, even if feedback fails. For inter-coded
streams, the SDK sends recovery feedback. Use `report_decode` and
`recycle_access_unit` if you need separate control of feedback and payload ownership.

## Encode an external access unit

1. Call `Sender::prepare_access_unit` to collect pending IDR requests.
2. If rate control is active, read `rate_recommendation` and apply the
   recommended bitrate before encoding.
3. Check `max_access_unit_bytes` before submitting the encoded data. The
   negotiated MTU and base FEC mode can limit the output size.

The adaptive sender uses the base FEC mode when a picture exceeds the capacity
of the stronger mode. If the sender rejects a large access unit, the transport
frame ID remains available. If the encoder advanced its prediction chain,
encode an IDR before you resume inter pictures.

## Set the pacing rate

`Sender::set_pacing_mbps` sets the rate within the configured and negotiated
ceiling. With rate control active, the controller sets the rate during feedback
polling. Each session has its own settings and measurements.

An adaptive external IDR may use a higher rate within the configured and
negotiated ceiling. Non-IDR pictures use the steady rate.
`active_pacing_mbps` reports the current rate.
`last_access_unit_pacing_mbps` reports the rate for the previous external access unit.

## Select a pixel format

Use `FrameBuffer` for tightly packed NV12, P010, P210, or planar 4:2:2.
The `VideoFrame` APIs carry 8-bit planar 4:2:2.

On macOS, use these methods:

- Use `encode_buffer` for the profile's bi-planar input.
- Use `encode_surface` for a borrowed native surface.
- Use `decode_pixel_buffer` for native output.

On Linux and Windows, use `HwProfile::HevcMain` or `--codec hevc` for 8-bit
NV12. The NV12 adapters report both 10-bit HEVC profiles as unsupported.
Use the same codec and pixel format on both peers.
