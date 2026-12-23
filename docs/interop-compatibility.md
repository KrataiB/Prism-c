# Interop compatibility

## What has been checked

- The [main CI run for `7cdeaa2`](https://github.com/KrataiB/Prism-c/actions/runs/51305191897)
  passed the Ubuntu, macOS, and Windows build and test matrix, the FFmpeg
  bridge checks on Ubuntu, and the independent Noise verifier.
- The OBS and VLC records below come from local loopback runs. Two physical
  peers, cross-host discovery, and a physical phone camera remain open field
  checks in the recorded results.
- To use the tools, start with [Prism on a LAN](getting-started.md) or [OBS and FFmpeg](bridge.md).

The earlier macOS bridge tests used FFmpeg 9.1 for RTP and the isolated
[`8.0-homebridge-darwin-arm64` build](https://github.com/homebridge/ffmpeg-for-homebridge/releases/tag/v2.2.2)
for SRT. The test verified the isolated build against its published SHA-256.

## Streaming rewrite results

| Check | Result |
| --- | --- |
| macOS workspace | 291 tests passed in debug and release. Three opt-in VideoToolbox tests passed separately. |
| Lint and additional tests | Formatting, Clippy, the optional JPEG XS suite, and five bounded fuzz harnesses passed. Miri passed the core, media, and session suites during the rewrite. It also passed the final owned-strip recycling test. |
| Mixed-revision storage and T4 | The `fef5c4d` and rewrite CLIs loaded each other's generated identity and `peers.txt` files. Each direction delivered four exact pictures per T4 layout. The PXV v1 bytes, PTS, and reported metadata matched. Both revisions parsed and serialized the same literal v1 pairing record byte for byte. |
| UDP rekey | The test completed a full rekey with cookie retry. It checked media before and after confirmation. The receiver used the new session ID after confirmation. |
| Independent Noise | The locked verifier passed for all four suites. |
| FFmpeg on macOS | All four RTP and MP4 cases decoded 60 numbered pictures with matching hashes. The SRT bridge delivered 60 matching pictures at intervals of 1,500 ticks. Both SRT demuxers reported an I/O error after the last picture. |
| Discovery and cancellation | The tests checked service withdrawal, a stalled child process, and port reuse. |
| Browser | The hub started, stopped, and switched viewer slots. The phone monitor displayed a synthetic feed. It returned to its waiting state on disconnect. A physical phone camera and cross-host browser setup still require tests. |
| VideoToolbox | 4K and 8K passed. The adaptive 1080p60 test decoded 10,800 pictures in three minutes. Its p95 from scheduled send time to decode was in the 10.3 ms histogram bucket. It recorded 22 send deadline misses. |
| Native live demo | The demo rendered 1080p video and decoded 344 of 346 pictures with zero reported errors. |
| Linux | The arm64 Lima VM passed release tests for the UDP batch, SDK, CLI, and Linux adapter. The Linux CLI sent four pictures per T4 layout to the macOS CLI by explicit address over the virtual link. PXV bytes and PTS matched. The SDK and UDP adapter also passed x86-64 GNU and musl cross-compilation. V4L2 runtime tests require a video device. |
| Windows | The CLI and Media Foundation adapter compiled for `x86_64-pc-windows-msvc` during this baseline. See the CI run above for later Windows test execution. |
| Receiver pause | An SDK loopback test queues an access unit before the receiver pauses past the silence interval. A zero-timeout poll returns the access unit after the pause. A separate test checks that sender silence still closes the receiver. |

Open field checks include two physical peers on wired and Wi-Fi links.
Cross-host discovery and explicit-address fallback with multicast blocked
also require tests. [Performance measurements](performance.md)

## Earlier interoperability results

| Profile | Direction | Tool | Result | Evidence |
| --- | --- | --- | --- | --- |
| Prism LAN | send → receive | `prism` CLI | Pass on loopback | Separate CLI processes delivered 600/600 frames. A 60-frame T4 test with variable PTS matched all 248,832,272 PXV bytes. With `auto`, hardware HEVC 4:2:2 decoded all 60 frames. |
| T4 NV12 | send → receive | `prism` CLI | Pass on IPv4 loopback | Four 1080p pictures used distinct U and V samples and irregular PTS. Their PXV files matched byte for byte. `pack --pix-format nv12` matched all 12,441,600 sample bytes from FFmpeg 9.1. |
| T4 NV12 | SDK over UDP | `prism-sdk` | Pass on IPv4 loopback | Burst FEC recovered a dropped data datagram. With the last strip absent, `HoldPrevious` displayed eight received strips at the deadline. It kept the current PTS and reused the previous bottom Y and UV rows. |
| T4 mixed layouts | P3 handshake | `prism-sdk` | Rejected as specified | Both `yuv422p`/`nv12` combinations gave the responder `P3Negotiation`. The sender timed out before it opened a media session. |
| Prism LAN discovery | send → receive | `prism` CLI | Partial | `recv --from camera --advertise studio` and `send --to studio` delivered 5/5 T4 frames with wildcard and ephemeral loopback binds. Apple's DNS-SD browser saw service withdrawal after a finite receive and after Ctrl-C during sender wait. Saved aliases delivered 5/5 frames with an explicit IP and without discovery. Cross-host discovery and blocked-multicast tests remain open. |
| H.264 external | send → receive | `prism` CLI | Pass | Both peers used `--codec h264`. The receiver delivered 60 frames. `ffprobe` reported 1920×1080 H.264. |
| H.264 recording | receive → MP4 | `prism` CLI | Pass on loopback | `recv --codec h264 --output x.mp4` accepted a hardware sender and a separate libx264 RTP ingest. The RTP case decoded 60/60 pictures in order with matching hashes and 60 fps MP4 PTS. |
| RTP | export → FFmpeg | FFmpeg 9.1 | Partial | Direct and captured runs decoded pictures 0–599 in order at 1920×1080. All 600 hashes matched. SDP reported H264/90000. The RTP intervals were 1,500 ticks. The capture contained RTCP sender reports. The FFmpeg recording used initial PTS intervals of 1 and 1,499 ticks. The receiver uses a timeout for export end-of-stream. The sink logged a timeout after the last picture and exited 0. |
| RTP | FFmpeg → ingest | FFmpeg 9.1 | Pass on loopback | The test decoded pictures 0–599 in order at 1920×1080 with 600 matching hashes. RTP intervals were 1,500 ticks. The capture contained sender reports and BYE. On BYE, the bridge drained all 600 pictures without a frame limit. Dropping an incomplete access unit preserved the next picture's timestamp. |
| SRT | OBS → ingest | OBS Studio 33.0.3 | Pass on loopback | An OBS Media Source sent moving test video to the listener. In 66 seconds, OBS reported 3,984 output frames and the bridge forwarded 3,975 access units. |
| SRT | export → OBS | OBS Studio 33.0.3 | Pass on loopback | The bridge sent 3,975 access units. The OBS recording decoded to 4,117 H.264 frames at 1920×1080 and 60 fps. The moving pictures spanned 65.30 seconds. The longest motion gap measured 300 ms. Both OBS instances and both bridges exited 0. The receiving OBS and ingest FFmpeg logged I/O errors at SRT close. |
| SRT | FFmpeg ↔ bridge | FFmpeg with libsrt | Partial | Both bridges transferred 600 access units. The sink decoded pictures 0–599 in order at 1920×1080 and 60 fps. All hashes matched. PTS intervals were 1,500 ticks. All commands exited 0. Both FFmpeg demuxers logged an I/O error when the sender closed after the last picture. |
| RTP | export → VLC | VLC 3.0.24 | Pass on loopback | VLC opened the H.264 SDP on an even port. It saved 20 distinct decoded snapshots during a 600-picture run. The source and both bridges exited 0. The test stopped VLC after it saved the snapshots. An earlier attempt with an odd port delivered zero pictures. |
| CLI and SDK | release and bridge cancellation | Ubuntu 26.04.1 arm64, Lima | Pass | 32 CLI tests, 11 SDK unit tests, 17 SDK integration tests, and the SDK doctest passed. Both bridge directions exited 1 on Ctrl-C and released their ports. |

## Earlier T4 loopback measurements

### Planar 4:2:2 over three minutes

The sender and receiver use the same clock. The test measures from send start
to completed decode. It uses the default 1,390-byte fragment width. The
receiver regenerates source pixels from each frame ID and checks every decoded
picture. `e2e_deadline_misses` counts missing pictures and completions after
16.67 ms. `send_deadline_misses` is the adaptive encoder counter.

Repeat the test with this command.

```sh
target/release/prism selftest --codec t4 --frames 10800 --json
```

The release build delivered 10,800 of 10,800 pictures. It recorded zero pixel
errors and zero expired strips. Median latency was 5.04 ms and p95 was 9.79 ms.
The run had 111 end-to-end deadline misses (1.03%). Adaptive mode was off and
its send counter reported zero misses.

The sender sent 8,264,415 packets at 532.23 Mb/s, including FEC and IPv4/UDP
headers. The run took 179.99 seconds and used 57.61 MiB peak resident memory.
The host's UDP full-buffer drop counter stayed constant.

Before the source generated pictures on demand, the command needed about
42 GiB for source pixels. One run delivered 10,799 of 10,800 pictures with
seven expired strips. All delivered pictures had exact pixels. The p95 was
11.14 ms. This run used a 16 GiB host with other local work in progress.

### Matched NV12 and planar 4:2:2 runs

Run each command in a fresh process on IPv4 loopback. Both cases use the same
1920×1080 moving-bar pattern. The NV12 input uses the luma and even chroma rows
from that pattern. It stores each chroma pair in U,V order. Each receiver checks
the decoded pixels and PTS against the source.

```sh
cargo build --release --locked -p prism-cli
target/release/prism selftest --codec t4 --pix-format nv12 --frames 10800 --json
target/release/prism selftest --codec t4 --pix-format yuv422p --frames 10800 --json
```

The runs use the default 1,390-byte fragment width and interleaved G8 burst FEC.
The p50 and p95 values measure from send start to decoded frame return. The
16.67 ms deadline uses the same start time. Missing frames count as misses.
Forward bitrate includes coded media, parity, Prism framing, and IPv4/UDP
headers over the nominal 180-second stream.

Both runs took 180.00 seconds on Apple M6 with macOS 27.3 and Rust 1.100.1.
They delivered all pictures with zero expired strips.

| T4 input | Complete frames | Sample errors | PTS errors | p50 | p95 | Deadline misses (16.67 ms) | Forward bitrate with FEC |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| NV12 4:2:0 | 10,800/10,800 | 0 | 0 | 4.84 ms | 5.90 ms | 24 (0.22%) | 488.03 Mb/s |
| Planar 4:2:2 | 10,800/10,800 | 0 | 0 | 4.82 ms | 6.53 ms | 22 (0.20%) | 532.23 Mb/s |

NV12 used 8.31% less forward bitrate for this source. These latency and
deadline results apply to this host and loopback workload.

## Fault checks

### Codec, packet, and session checks

- The T4 NV12 codec rejected a short output buffer and invalid strip magic.
  The worst-case 144-row strip used 421,203 coded bytes and decoded exactly.
  Literal fixtures check both P3 T4 tuples, both PXV v1 format bytes,
  malformed headers, and truncation.
- Run `python3 -B tests/interop/verify_t4_nv12.py target/release/prism`.
  This check compares playback bytes and tests `selftest` and two-process recording.
  It repacks NV12 through planar PXV and checks the format mismatch error.
  It interrupts a receiver before and after connection.
- The UDP relay test used seed 5260 to select strips. It dropped one repairable
  packet and three packets from another picture. It also duplicated one packet
  and changed the order of one packet. The CLI reported one FEC repair.
  The receiver omitted picture 10. The other 59 pictures matched pixels and PTS.
- An SDK session resumed after 5.3 seconds without video. It rejected an
  access unit one byte larger than the negotiated limit with a 512-byte
  fragment width. It transferred data again after timeout and rebind to the
  same receiver address.
- The CLI rejected an incorrect pairing code. It accepted repeated saves of
  the same key. It kept the saved record when another key used the same name.

### Bridge and process checks

- Missing FFmpeg, missing libsrt, invalid SDP, and occupied RTP or RTCP ports
  produced explicit errors and exit 1. The ingest bridge reported an FFmpeg
  exit before the first RTP packet. A bounded receiver also exited 1 when
  it delivered zero requested frames.
- In two active RTP export runs, Ctrl-C returned in under 10 ms. The bridge
  reaped FFmpeg and freed the ports. At initial setup, both bridge directions
  exited 1 within 0.11 seconds of Ctrl-C and reaped FFmpeg. The advertised
  receiver exited 1, withdrew its service, and released its UDP port in
  1.22 seconds.
- One FFmpeg stand-in did not read stdin. Active RTP ingest exited 1 after a
  pipe timeout in 5.06 to 5.10 seconds. Ctrl-C stopped it in 12 to 21 ms.
  Both cases reaped the child and released the Prism, RTP, and RTCP ports.
  Active SRT export detected the same stall and exited 1 after 5.42 seconds
  from sender launch. It reaped the child and freed the Prism port.
- `doctor` reported H.264, MPEG-TS, and RTP ready with both FFmpeg builds.
  It returned 1 for Homebrew FFmpeg because that build lacks SRT. It returned
  0 for the build with libsrt. It returned 1 for a stand-in that exited 32
  and for a stand-in that stopped responding. The latter check took 3.01
  seconds and reaped all three child processes.

### Local queue checks

- Parallel SDK release tests reproduced macOS `ENOBUFS` (errno 55) on a
  1,430-byte send. A separate RAW run sent 3,365 datagrams successfully.
  The receiver read 2,871 datagrams and completed seven strips.
- A T4 run read 2,276 datagrams. One picture expired after 103.80 ms with
  eight of nine strips. The UDP adapter limits retries for transient `ENOBUFS`.
  The RAW, L2, and L3 tests request 100 Mb/s. The T4 default-budget test
  requests 600 Mb/s to limit queue pressure. The zero-timeout and expiry
  tests send only the pictures that they check. The feedback test waits
  for UDP feedback.
- Two parallel CLI RTP tests sometimes timed out during peer setup. Their
  fixtures now pass bound RTP and RTCP sockets directly to the ingest worker.
  This preserves the port reservations during setup.

## Bridge latency

A single-host RTP harness measured the time between source and export RTP
marker receipt. The median was 67.31 ms and p95 was 72.29 ms. This interval
includes two bridges, one Prism session, and their buffers.

Two single-host SRT runs configured 120 ms of latency on each external leg.
They measured from complete MPEG-TS pipe writes to mux submission in the
receiving FFmpeg. The default sink measured 294.94 ms median and 2,844.71 ms
p95 across 600 pictures. With `-analyzeduration 100000`, it measured 291.81 ms
median and 317.17 ms p95. Both runs decoded and matched all 600 picture hashes.

## Repeat the checks

Run repository verification in GitHub Actions. See the [CI workflow](../.github/workflows/ci.yml) for the runner setup.

The bridge carries 90 kHz timestamps through its local MPEG-TS pipe. Use RTP
wire timestamps to check pacing. The FFmpeg RTP demuxer may represent the
first interval differently in a remuxed recording. Use FFmpeg 6.1 or later for
read-rate control. On disposable Linux runners, CI sets `net.core.rmem_max` to
at least 2 MiB. This lets the kernel use the verifier's requested receive buffer.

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

Linux CI runs 60-frame FFmpeg tests, an MP4 test, and a bridge shutdown test.
An Ubuntu 24.04 arm64 VM with FFmpeg 6.1.1 passed all five bridge cases and the
shutdown check. An earlier Lima run passed the release CLI and SDK suites and
the CLI handshake cancellation check. The FFmpeg, OBS, and DNS-SD measurements
above ran on macOS.

An earlier macOS workspace run passed 276 tests with default test parallelism
and skipped three opt-in UHD hardware tests. The release CLI, SDK, and platform
suites passed. The standalone SDK release integration suite passed 17 tests.
Formatting, Clippy, and all four independent Noise vectors passed.
