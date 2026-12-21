# Interop compatibility

Observed results for the proposed release. Each row describes the environment
and any remaining acceptance criteria.

Bridge measurements ran on an Apple M6 with macOS 27.3 and Rust 1.100.1.
RTP used Homebrew FFmpeg 9.1 with RTP, MPEG-TS, H.264, and libx264. SRT used
the isolated `8.0-homebridge-darwin-arm64` build from
[Homebridge v2.2.2](https://github.com/homebridge/ffmpeg-for-homebridge/releases/tag/v2.2.2),
verified against its published SHA-256. The Homebrew binary on this machine
lacks libsrt.

| Profile | Direction | External tool | Result | Evidence / how to repeat |
| --- | --- | --- | --- | --- |
| Prism LAN | send -> recv | `prism` CLI | pass on loopback | 600/600 frames over separate CLI processes. A separate 60-frame PXV fixture with variable PTS matched all 248,832,272 bytes after T4 transfer. `auto` selected hardware HEVC 4:2:2 and all 60 frames decoded. |
| Prism LAN, T4 NV12 | send -> recv | `prism` CLI | pass on IPv4 loopback | Four 1080p NV12 pictures with distinct U and V and irregular PTS matched the source PXV byte for byte across two processes. `pack --pix-format nv12` matched all 12,441,600 sample bytes from FFmpeg 9.1. |
| Prism LAN, T4 NV12 | SDK UDP | `prism-sdk` | pass on IPv4 loopback | Burst FEC recovered a dropped data datagram. A skipped last strip yielded eight of nine strips at the display deadline under `HoldPrevious`, with the current PTS and the previous bottom Y and UV rows. |
| Prism LAN, T4 mixed formats | P3 handshake | `prism-sdk` | rejected as specified | Both `yuv422p`/`nv12` pairings returned `P3Negotiation` on the responder, and the sender timed out without establishing a media session. |
| Prism LAN | send -> recv | `prism` CLI, advertised | partial | Paired `recv --from camera --advertise studio` and `send --to studio` delivered 5/5 T4 frames with wildcard and ephemeral loopback binds. Apple's DNS-SD browser observed withdrawal after a finite receive and after Ctrl-C while waiting for a sender. The saved aliases delivered 5/5 frames with an explicit IP and discovery unused. Cross-host discovery and a run with multicast blocked remain open. |
| Prism LAN | send -> recv | `prism` CLI, H.264 external | pass | `--codec h264` both sides: 60 frames received, output is 1920x1080 H.264 (`ffprobe`) |
| Prism LAN | send -> recv | `prism` CLI, H.264 -> MP4 | pass on loopback | `recv --codec h264 --output x.mp4` accepted a hardware H.264 sender and a separate libx264 RTP ingest. The RTP fixture produced 60/60 strictly decoded pictures matching the source hashes and order, with 60 fps MP4 PTS. |
| RTP | export -> FFmpeg | FFmpeg 9.1 | partial | Direct and captured delivery strictly decoded pictures 0–599 in order, with all 600 hashes matching the source at 1920×1080. SDP identified H264/90000. All wire intervals were 1,500 ticks, and the capture showed RTCP sender reports. The FFmpeg recording represented the first interval as a 1-tick step followed by a 1,499-tick step. Export leaves end-of-stream to the receiver's timeout. The test sink logged a timeout after the final picture and exited 0. |
| RTP | FFmpeg -> ingest | FFmpeg 9.1 | pass on loopback | Strict decode received pictures 0–599 in order at 1920×1080, with 600 matching hashes and 1,500-tick RTP intervals. Sender reports and BYE were captured. The ingest bridge drained all 600 pictures on BYE without a frame limit. Dropping an incomplete access unit leaves the next picture's timestamp intact. |
| SRT | OBS -> ingest | OBS Studio 33.0.3 | pass on loopback | An OBS Media Source with moving test video streamed into the ingest listener. OBS reported 3,984 frames output and the bridge forwarded 3,975 access units in the 66-second repeat. |
| SRT | export -> OBS | OBS Studio 33.0.3 | pass on loopback | The export bridge sent 3,975 access units. A strict decode of the OBS recording produced 4,117 H.264 frames at 1920×1080 and 60 fps. Moving pictures spanned 65.30 seconds with a longest observed motion gap of 300 ms. Both OBS instances and bridges exited 0. The receiving OBS and ingest FFmpeg logged I/O errors at SRT close. |
| SRT | FFmpeg <-> bridge | libsrt-enabled FFmpeg | partial | Both bridges transferred 600 access units. Strict decode received pictures 0–599 in order at 1920×1080 and 60 fps, with 600 matching decoded frame hashes and 1,500-tick PTS spacing. All commands exited 0. Both FFmpeg demuxers reported an I/O error when the SRT sender closed after the final picture. |
| RTP | export -> VLC | VLC 3.0.24 | pass on loopback | VLC opened the H.264 SDP on an even RTP port and saved 20 distinct decoded snapshots during a 600-picture run. The source and both bridges exited 0. The test stopped VLC after collecting the snapshots. An earlier odd-port attempt received no pictures. |
| Prism LAN | two machines | real hardware | pending | No two-machine test was run. |
| Prism LAN | direct-address fallback with multicast blocked | real network | pending | Explicit-address pairing worked on the local host. A test with multicast blocked remains open. |
| CLI and SDK | release and bridge cancellation | Ubuntu 26.04.1 arm64, Lima | pass | 32 CLI tests, 11 SDK unit tests, 17 SDK integration tests, and the SDK doctest passed. Both real CLI bridge directions exited 1 on Ctrl-C and released their ports. |
| CLI and SDK | Windows | Windows | pending | Execution requires a Windows host. |

## Prism LAN measurement (3 minutes, 1080p60, T4)

The loopback test uses a common clock for send start through completed decode
at the default 1,390-byte fragment width. The receiver checks every decoded
picture against the synthetic source, regenerating reference pixels by frame
ID. A picture that completes after 16.67 ms or is absent contributes an
`e2e_deadline_misses` event. `send_deadline_misses` is the separate adaptive
encoder counter.

Repeat with `target/release/prism selftest --codec t4 --frames 10800 --json`.

The updated release build delivered 10,800 of 10,800 pictures with zero pixel
errors and zero expired strips. Median latency was 5.04 ms and p95 was
9.79 ms against the 16.67 ms target. There were 111 end-to-end deadline
misses (1.03% of pictures). The adaptive send counter reported zero with
adaptive mode disabled. The run sent 8,264,415 packets at 532.23 Mb/s
including FEC and IPv4/UDP headers. It took 179.99 seconds, used 57.61 MiB
peak resident memory, and the host's UDP full-buffer drop counter stayed
unchanged during the run.

Before streaming the synthetic source on demand, the release command needed
roughly 42 GiB of source pixels. One run delivered 10,799 of 10,800 pictures,
with seven expired strips, zero pixel errors in delivered pictures, and
11.14 ms p95. This occurred on a 16 GiB host with other local work running.

### Matched T4 NV12 and planar 4:2:2 loopback

Run each release command in a fresh process on IPv4 loopback. Both use the
same 1920×1080 synthetic moving-bar source. The NV12 input takes the same
luma and the even chroma rows from that source and stores each chroma pair
as U,V. Each receiver checks its decoded frame against the corresponding
input layout and PTS.

```sh
cargo build --release --locked -p prism-cli
target/release/prism selftest --codec t4 --pix-format nv12 --frames 10800 --json
target/release/prism selftest --codec t4 --pix-format yuv422p --frames 10800 --json
```

The two runs use the default 1,390-byte fragment width and interleaved G8
burst FEC. p50 and p95 measure elapsed time from send start to decoded
frame return. The deadline is one 60 Hz frame interval (16.67 ms), measured
from the same start time. Missing frames also count as deadline misses.
Forward bitrate counts the coded media, parity, Prism framing and IPv4/UDP
headers over the nominal 180-second stream.

The release runs took 180.00 seconds each on Apple M6, macOS 27.3, with
Rust 1.100.1. Both received all 10,800 pictures with zero expired strips.

| T4 input | Complete frames | Sample errors | PTS errors | p50 | p95 | Deadline misses (16.67 ms) | Forward bitrate with FEC |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| NV12 4:2:0 | 10,800/10,800 | 0 | 0 | 4.84 ms | 5.90 ms | 24 (0.22%) | 488.03 Mb/s |
| Planar 4:2:2 | 10,800/10,800 | 0 | 0 | 4.82 ms | 6.53 ms | 22 (0.20%) | 532.23 Mb/s |

NV12 used 8.31% less forward bitrate for this source. The latency distribution
and deadline counts describe this host and loopback workload.

## Fault checks

- The T4 NV12 codec rejected a short output buffer and invalid strip magic.
  The worst-case 144-row strip consumed exactly 421,203 coded bytes and
  round-tripped. Literal fixtures cover both P3 T4 tuples, both PXV v1
  format bytes, malformed headers, and truncation.
- The NV12 CLI interoperability check runs with
  `python3 -B tests/interop/verify_t4_nv12.py target/release/prism`.
  It compares playback pipe bytes, checks T4 selftest and two-process
  recording, repacks NV12 through planar PXV, checks the format mismatch
  diagnostic, and interrupts a receiver both before and after connection.

- Seed 5260 selected the strips for a real UDP relay test. The relay dropped
  one repairable packet and three packets from another picture, duplicated one
  packet, and reordered one. The CLI reported one FEC repair. The receiver
  omitted only picture 10, and all 59 delivered pictures matched the source
  pixels and PTS.
- An SDK session resumed after 5.3 seconds without video, rejected an access
  unit one byte above its negotiated size at a 512-byte fragment width, and
  transferred again after timeout and rebind on the same receiver address.
- The CLI refused an incorrect pairing code, accepted repeated saves of the
  same key, and preserved the saved record when another key used the same name.
- Missing FFmpeg, missing libsrt, invalid SDP and occupied RTP or RTCP ports
  produced explicit errors and exit 1. When FFmpeg exited before the first
  RTP packet, ingest reported the child exit. A bounded Prism receiver also
  exited 1 after receiving zero requested frames. In two runs, Ctrl-C during
  active RTP export returned in under 10 ms, reaped FFmpeg, and freed the
  ports for reuse. During initial setup, both bridge directions exited 1
  within 0.11 seconds after Ctrl-C and reaped FFmpeg. The advertised receiver
  exited 1, withdrew its service, and freed the UDP port in 1.22 seconds.
  With an FFmpeg stand-in that never read stdin, active RTP ingest exited 1
  in 5.06 to 5.10 seconds on pipe timeout and 12 to 21 ms on Ctrl-C. Each
  run reaped the child and freed the Prism, RTP, and RTCP ports. Active SRT export diagnosed
  the same pipe stall and exited 1 in 5.42 seconds from sender launch. It
  reaped the child and freed the Prism port.
- `doctor` reported H.264, MPEG-TS, and RTP ready with both FFmpeg builds.
  Homebrew FFmpeg exited 1 for missing SRT. The libsrt build exited 0. A
  stand-in that exited 32 and one that hung each produced doctor exit 1.
  The hung probe returned in 3.01 seconds with all three child processes reaped.
- Parallel SDK release runs reproduced macOS `ENOBUFS` (errno 55) on a
  1,430-byte send. In a separate RAW run, 3,365 successful sends yielded
  2,871 received datagrams and seven completed strips. A T4 run received
  2,276 datagrams and expired one picture with eight of nine strips assembled
  after a 103.80 ms budget. The UDP adapter now bounds retries for transient
  `ENOBUFS`. The RAW, L2 and L3 round trips request 100 Mb/s and the T4
  default-budget test requests 600 Mb/s to limit queue pressure. The
  zero-timeout and loss-expiry cases send only the pictures needed for their
  assertions. The feedback test waits for its UDP feedback to arrive.
- Two parallel CLI RTP tests intermittently timed out waiting for their
  Prism peer. The fixtures now carry the bound RTP and RTCP sockets into
  the ingest worker, closing the gap between choosing the ports and
  starting the bridge.

## Bridge transit

A single-host RTP run measured 67.31 ms median and 72.29 ms p95 between
source and export RTP marker receipt at the harness. This spans two bridges
and one Prism session, including their buffering.

Two single-host SRT runs used 120 ms of configured latency on each external
leg and measured from completed source MPEG-TS pipe writes to mux submission
in the receiving FFmpeg. The default sink probe yielded 294.94 ms median and
2,844.71 ms p95 over all 600 pictures. With `-analyzeduration 100000` on the
sink, median was 291.81 ms and p95 was 317.17 ms. Both runs decoded all
600 pictures and matched the source hashes.

## Repeating the checks

The bridge carries 90 kHz timestamps through its local MPEG-TS pipe. Use the
RTP wire timestamps when checking pacing. FFmpeg's RTP demuxer may represent
the first interval differently in a remuxed recording. Use FFmpeg 6.1 or newer
for the RTP fixture's read-rate control. On Linux, CI raises `net.core.rmem_max`
to at least 2 MiB on the disposable runner so the kernel honors the verifier's
bounded receive-buffer request.

```sh
cargo build --locked --release -p prism-cli
python3 tests/interop/verify_bridge_interop.py target/release/prism \
  /path/to/srt-enabled/ffmpeg ffprobe srt --frames 600 --export
python3 tests/interop/verify_bridge_interop.py target/release/prism \
  ffmpeg ffprobe rtp --frames 600
python3 tests/interop/verify_bridge_interop.py target/release/prism \
  ffmpeg ffprobe rtp --frames 600 --export
python3 tests/interop/verify_bridge_interop.py target/release/prism \
  ffmpeg ffprobe rtp --frames 600 --export --direct-rtp
python3 tests/interop/verify_bridge_interop.py target/release/prism \
  ffmpeg ffprobe rtp --frames 60 --mp4
python3 -B tests/interop/verify_bridge_shutdown.py target/release/prism --ffmpeg ffmpeg
python3 tests/interop/verify_discovery_shutdown.py target/release/prism # macOS
cargo test --locked --workspace --all-targets
cargo test --release --locked -p prism-cli -p prism-sdk
cargo test --release --locked -p prism-sdk --test sdk_integration
```

The Linux CI definition includes the 60-frame FFmpeg, MP4, and bridge
shutdown checks. All five bridge cases and the shutdown check also passed in
an Ubuntu 24.04 arm64 VM with FFmpeg 6.1.1. An earlier Lima run covered the
release CLI and SDK suites and real CLI handshake cancellation. The FFmpeg,
OBS, and DNS-SD measurements above ran on macOS.

On macOS the workspace test command passed with its default test
parallelism (276 passed, three opt-in UHD hardware tests ignored). The
release CLI, SDK, and platform suites passed, as did the standalone SDK
release integration command (17 tests). The formatting and Clippy checks
and all four independent Noise interoperability vectors passed.
