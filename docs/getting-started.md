# Getting started: two machines, OBS, and FFmpeg

The [interop compatibility table](interop-compatibility.md) lists the observed
loopback results and the outstanding two-machine checks.

This guide takes one 1080p60 video stream from one machine to another on a
wired IPv4 LAN. It covers the three profiles of the first release:

| Profile | Use it for | External tool |
| --- | --- | --- |
| Prism LAN | Prism to Prism, lossless T4 4:2:2 or opt-in 4:2:0 | `prism send`/`prism recv` |
| SRT | OBS Studio or a libsrt-enabled FFmpeg | `prism bridge` |
| RTP | FFmpeg or VLC with an SDP | `prism bridge` |

Audio, HEVC bridging, NDI, Wi-Fi and WAN are not part of this release.

## 1. Build

```sh
cargo build --release
# The binary is target/release/prism
```

## 2. Exchange identities

Each machine has an X25519 identity in a key file. On both machines:

```sh
prism identity show          # prints the public key and a short fingerprint
```

Compare the six-digit code from each side. `prism pair` computes the same
code on both machines when both public keys match, so reading it aloud twice
confirms the exchange:

```sh
# On the receiver, with the sender's public key:
prism pair --peer-pub SENDER_PUBLIC_KEY
# Then save the peer under a name after both sides read the same code:
prism pair --save camera --peer-pub SENDER_PUBLIC_KEY --confirm CODE
```

`--save` writes `peers.txt` next to the identity file (atomically). Saving
the same key again updates the name; saving a different key under an existing
name is refused. The `--confirm` code must match the code printed for that
pair of keys.

## 3. Receive on one machine

```sh
prism recv --bind 0.0.0.0:5290 --from camera --advertise studio --output received.pxv
```

`--advertise studio` publishes the receiver over mDNS/DNS-SD. `--from camera`
takes the peer key from `peers.txt`. Without multicast, skip `--advertise`
and use the sender's explicit-address command below.

Ctrl-C stops the receiver during setup or a receive wait. The command exits
with status 1 and withdraws any DNS-SD advertisement.

## 4. Discover and send

```sh
prism discover                       # names, addresses, fingerprints, paired or not
prism send --to studio --synthetic --frames 60
```

Without `--peer`, `--to` selects a discovered service by name and matches its
fingerprint to a saved public key. If names are duplicated or multicast is
unavailable, use `--to SAVED_PAIRING_NAME --peer IP:PORT` instead.

### Lossless T4 with an NV12 source

For 8-bit 4:2:0 at 1080p60, choose `--codec t4 --pix-format nv12` on both
Prism peers. `--codec t4` with the pixel format omitted selects planar
4:2:2. A format mismatch fails the session handshake.

```sh
prism pack --input source.mov --output source.pxv --pix-format nv12
# Receiver
prism recv --from camera --bind 0.0.0.0:5290 --codec t4 --pix-format nv12 \
  --output received.pxv
# Sender
prism send --to studio --peer 192.0.2.20:5290 --codec t4 --pix-format nv12 \
  --input source.pxv
prism info received.pxv
prism play received.pxv
```

For video import, FFmpeg scales as needed to 1920×1080 and produces NV12.
NV12 import uses the video's presentation timestamps, rescaled to the 90 kHz
clock. `--fps` sets the nominal rate in the header while keeping those
timestamps. Set the same nominal frame rate on both peers. Use `.pxv` on
receive to record the exact decoded samples and PTS. `play` reads the stored
pixel format and plays at the nominal rate through `ffplay`.

If an input PXV uses the other pixel format, write a converted file with
`prism pack --input source.pxv --output converted.pxv --pix-format nv12`
or `--pix-format yuv422p`. Converting PXV retains luma and PTS. Converting
to NV12 selects the even chroma rows, and converting to 4:2:2 repeats each
NV12 chroma row twice. Once the source has the selected layout, T4 transports
its Y, U, V and PTS without change.

```sh
prism selftest --codec t4 --pix-format nv12 --frames 10800 --json
```

The OBS and FFmpeg bridge examples below use the existing H.264 NV12 path.

## 5. Check the machine

```sh
prism doctor          # human-readable
prism doctor --json   # machine-readable, exit 1 when a check fails
```

`doctor` checks the identity, saved peers, LAN address, and FFmpeg bridge
capabilities. It checks H.264's `h264_metadata` bitstream filter, MPEG-TS
muxing and demuxing over pipes, and the formats and protocols used by each
edge. The FFmpeg probes have a three-second timeout. Use `--ffmpeg PATH`
to check a specific executable. An FFmpeg build without SRT can pass the
RTP check and still return exit 1. Use `ffmpeg-full` (Homebrew) or another
build with `libsrt` for SRT.

## 6. OBS over SRT

Set OBS to 1920×1080 at 60 fps, with a H.264 encoder and an 8-bit SDR NV12
output. In each example, substitute the IPv4 address and public key of the
Prism endpoint named in the command. Use `--ffmpeg PATH` on the bridge if
the libsrt-enabled build is outside `PATH`.

### OBS sends to Prism

Start the Prism receiver, then the ingest bridge. In OBS, open
**Settings → Stream**, select **Custom**, set the server to
`srt://BRIDGE_IP:9000?mode=caller&latency=120000`, leave the stream key empty,
and start streaming.

```sh
# Prism receiver, paired with the ingest bridge's identity
prism recv --bind 0.0.0.0:5290 --peer-pub INGEST_KEY \
  --codec h264 --output received.h264

# Machine running the ingest bridge
prism bridge ingest --url "srt://0.0.0.0:9000?mode=listener" \
  --peer 192.0.2.20:5290 --peer-pub RECEIVER_KEY --pix-format nv12
```

### Prism sends to OBS

Add a **Media Source** in OBS. Uncheck **Local File**, set **Input** to
`srt://0.0.0.0:9000?mode=listener&latency=120000`, and set **Input Format**
to `mpegts`. Activate the scene before starting the export bridge, then
start the Prism sender.

```sh
# Export bridge. 192.0.2.30 is the OBS machine.
prism bridge export --bind 0.0.0.0:5290 \
  --url "srt://192.0.2.30:9000?mode=caller" \
  --peer 192.0.2.10:5291 --peer-pub SENDER_KEY --pix-format nv12

# Prism sender. 192.0.2.20 is the export bridge.
prism send --bind 0.0.0.0:5291 --peer 192.0.2.20:5290 \
  --peer-pub EXPORT_KEY --codec h264 --synthetic
```

For the opposite SRT connection setup, put `mode=caller` and the listener's
IP on the connecting endpoint, and `mode=listener` and a local bind address
on the listening endpoint. Start the listener first. The bridge's
`--latency-ms 120` uses milliseconds. A `latency=120000` URL setting uses
microseconds and overrides the bridge flag. [OBS SRT guide](https://obsproject.com/kb/srt-protocol-streaming-guide)

## 7. FFmpeg over RTP

Use an even UDP port for RTP and reserve the next port for RTCP. The SDP
connection address and media port describe the RTP destination. On ingest,
`--url` specifies the local IPv4 bind address and media port. Use `0.0.0.0`
to receive on any interface, or a specific local IP. The local SDP must
describe a single H.264 video stream at 90 kHz and match the media port.

### FFmpeg sends to Prism

Generate the SDP with a one-picture run before starting the live source.
Start the Prism receiver as in the SRT example, then start the ingest bridge
before the live FFmpeg command. These RTP commands run on the same machine.

```sh
ffmpeg -f lavfi -i testsrc2=size=1920x1080:rate=60 -frames:v 1 \
  -c:v libx264 -pix_fmt yuv420p -f rtp -sdp_file source.sdp rtp://127.0.0.1:5006

prism bridge ingest --url rtp://127.0.0.1:5006 --sdp source.sdp \
  --peer 192.0.2.20:5290 --peer-pub RECEIVER_KEY --pix-format nv12

ffmpeg -re -f lavfi -i testsrc2=size=1920x1080:rate=60 -c:v libx264 \
  -preset ultrafast -tune zerolatency -pix_fmt yuv420p -g 60 \
  -rtpflags send_bye -f rtp rtp://127.0.0.1:5006
```

### Prism sends to FFmpeg or VLC

Start the player with an SDP like this one. Set both addresses to the
player's IPv4 address when the player runs on another machine.

```sdp
v=0
o=- 0 0 IN IP4 127.0.0.1
s=Prism H.264
c=IN IP4 127.0.0.1
t=0 0
m=video 5004 RTP/AVP 96
a=rtpmap:96 H264/90000
a=fmtp:96 packetization-mode=1
```

```sh
ffplay -protocol_whitelist file,rtp,udp player.sdp
# Or open player.sdp as a file in VLC.

prism bridge export --bind 0.0.0.0:5290 --url rtp://127.0.0.1:5004 \
  --sdp out.sdp --peer 192.0.2.10:5291 --peer-pub SENDER_KEY --pix-format nv12
```

Then start the Prism H.264 sender as in the SRT example. FFmpeg writes
`out.sdp` after probing the first video data, so use the prepared
`player.sdp` when the player needs to listen from the first picture.
Keep the destination address and port consistent in both places.
RTP export uses RTCP sender reports. The player detects the end of the
stream through its own receive timeout.

## 8. Verify that the picture arrived

- Prism to Prism: `recv` prints `received N frames | FEC repaired=M` and exits
  non-zero when `--frames` was requested and not all arrived.
- H.264 recording: `prism recv --codec h264 --output received.mp4 ...` uses
  FFmpeg to copy the video into MP4. Set `--fps` to the sender's frame rate;
  the Annex B remux uses that fixed rate to generate MP4 timestamps.
- Bridge: each command prints `bridge <direction> <edge> finished: N access
  units` on success. Ctrl-C interrupts the bridge, reaps FFmpeg, and returns
  exit 1. A blocked FFmpeg pipe write fails after five seconds.
- FFmpeg sink: `ffprobe -count_frames -show_entries stream=nb_read_frames,width,height out.h264`
  reports the decoded frame count and dimensions.

## Matching settings across a Prism link

Both ends must offer the same codec profile, pixel format and geometry. A
Prism sender using the hardware H.264 encoder negotiates NV12 at 1080p; a
bridge defaults to 4:2:2. Pass `--pix-format nv12` to a bridge that talks to
an H.264 High sender, and keep `--fps` equal on both sides. When negotiation
fails, the CLI reports `P3_ERR_NEGOTIATION`: compare `--codec`, `--pix-format`
and `--fps` on both commands.

## Troubleshooting

| Symptom | Cause | Fix |
| --- | --- | --- |
| `handshake timed out` | Wrong port, firewall, or a peer key mismatch | Check `--peer`, the listener address, and the public keys |
| `P3_ERR_NEGOTIATION` | Different codec, pixel format, fps, or geometry | Align `--codec`, `--pix-format`, `--fps` |
| `P3_ERR_PROLOGUE` | Key file or peer key does not match | Re-check `identity show` and `--peer-pub` |
| `no Prism receivers answered` | No receiver advertising, or multicast blocked | Start `recv --advertise`, or connect by IP |
| FFmpeg `Protocol not found` for SRT | FFmpeg built without libsrt | Install `ffmpeg-full` or set `--ffmpeg PATH` |
