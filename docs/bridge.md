# Connect Prism to OBS or FFmpeg

Use SRT with OBS Studio or RTP with FFmpeg and VLC. These examples carry
1080p60 H.264 video only. Install the [Prism CLI](getting-started.md#install-the-cli)
on the Prism endpoints. Put FFmpeg in `PATH` on the bridge and on any Prism
receiver that saves H.264, including to a `.h264` file. For SRT, the bridge
needs an FFmpeg build with `libsrt`. Run `prism doctor` on the bridge to
check FFmpeg features.

Use Bash or Git Bash on Windows. Run each example in a fresh working
directory under `visual-test-out/` for the recordings and SDP files. Where
an example uses several terminals on the same machine, open them in that
same working directory.

Use `prism identity show` on each Prism endpoint. Replace each `*_KEY` below with the public key of the named Prism endpoint and each `*_IP` with its IPv4 address. Compare the pairing codes as described in the [LAN guide](getting-started.md#pair-the-computers). Keep identity files private. If FFmpeg is outside `PATH`, add `--ffmpeg PATH` to the bridge command.

## OBS sends to Prism

1. Start the Prism receiver and then the ingest bridge:

   ```sh
   # Prism receiver
   prism recv --bind 0.0.0.0:5290 --peer-pub INGEST_KEY \
     --codec h264 --output received.h264

   # Machine running the ingest bridge
   prism bridge ingest --url 'srt://0.0.0.0:9000?mode=listener' \
     --peer RECEIVER_IP:5290 --peer-pub RECEIVER_KEY --pix-format nv12
   ```

2. In OBS, select 1080p60 with an H.264 encoder and 8-bit SDR NV12 output. Under **Settings → Stream**, select **Custom**. Enter `srt://BRIDGE_IP:9000?mode=caller&latency=120000` as the server and leave the stream key empty. Start streaming.
3. Check that the receiver saves video. For an MP4 recording, use
   `--output received.mp4 --fps 60` on the receiver.

## Prism sends to OBS

1. Add a **Media Source** in OBS. Clear **Local File**, set **Input** to `srt://0.0.0.0:9000?mode=listener&latency=120000`, and set **Input Format** to `mpegts`. Activate the scene.
2. Start the export bridge, then start the sender. The sender needs an available H.264 encoder through the local hardware codec adapter.

   ```sh
   # Export bridge
   prism bridge export --bind 0.0.0.0:5290 \
     --url 'srt://OBS_IP:9000?mode=caller' \
     --peer SENDER_IP:5291 --peer-pub SENDER_KEY --pix-format nv12

   # Prism sender
   prism send --bind 0.0.0.0:5291 --peer BRIDGE_IP:5290 \
     --peer-pub EXPORT_KEY --codec h264 --synthetic --frames 600
   ```

3. Look for the test pattern in the OBS preview. Start the SRT listener before the caller. If you change the latency, note that the SRT URL uses microseconds and Prism's `--latency-ms` uses milliseconds. [OBS SRT guide](https://obsproject.com/kb/srt-protocol-streaming-guide)

## FFmpeg sends to Prism

Use an even UDP port for RTP and leave the next port available for RTCP. This example runs FFmpeg and the ingest bridge on the same machine. Start the Prism receiver from [OBS sends to Prism](#obs-sends-to-prism), then generate an SDP file, start the ingest bridge in one terminal, and start FFmpeg in another:

```sh
# Create the SDP file first
ffmpeg -f lavfi -i testsrc2=size=1920x1080:rate=60 -frames:v 1 \
  -c:v libx264 -pix_fmt yuv420p -f rtp -sdp_file source.sdp rtp://127.0.0.1:5006

# Start the bridge using that file
prism bridge ingest --url rtp://127.0.0.1:5006 --sdp source.sdp \
  --peer RECEIVER_IP:5290 --peer-pub RECEIVER_KEY --pix-format nv12

# Start the source in another terminal
ffmpeg -re -f lavfi -i testsrc2=size=1920x1080:rate=60 -c:v libx264 \
  -preset ultrafast -tune zerolatency -pix_fmt yuv420p -g 60 \
  -rtpflags send_bye -f rtp rtp://127.0.0.1:5006
```

The example FFmpeg command requires `libx264`.

## Prism sends to FFmpeg or VLC

This example runs the player and the export bridge on the same machine. Save this as `player.sdp`:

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

Start `ffplay -protocol_whitelist file,rtp,udp player.sdp` or open `player.sdp` in VLC. In another terminal, start the export bridge:

```sh
prism bridge export --bind 0.0.0.0:5290 --url rtp://127.0.0.1:5004 \
  --sdp out.sdp --peer SENDER_IP:5291 --peer-pub SENDER_KEY --pix-format nv12
```

Then start the [Prism sender command](#prism-sends-to-obs). Open `player.sdp` before starting the stream so the player can receive the first picture. The bridge writes `out.sdp` after it sees video. For a player on another machine, use its IPv4 address in both SDP address fields and in the bridge's `--url`.

## Check the result

The bridge prints the number of video units it forwarded. Check the actual picture in the player or inspect an H.264 recording with `ffprobe -count_frames -show_entries stream=nb_read_frames,width,height received.h264`. If the Prism endpoints cannot connect, check their public keys, ports, and matching video settings. For tested combinations and known limits, see [interop compatibility](interop-compatibility.md).
