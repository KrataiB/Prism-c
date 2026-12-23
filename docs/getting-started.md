# Send video between two computers

<a name="getting-started-two-machines-obs-and-ffmpeg"></a>

Start with 60 generated frames on two computers connected to the same wired IPv4 network. You will end up with a recording on the receiver. For a test on one computer, start with the [README quick start](../README.md#try-it-on-one-machine).

<a id="1-build"></a>

## Install the CLI

On both computers, install [Rust through rustup](https://rustup.rs/) and [clone Prism](../README.md#try-it-on-one-machine). From the repository root, build and install the `prism` command:

```sh
cargo install --locked --path apps/prism-cli
```

If `prism` is missing, reopen your shell or add Cargo's `bin` directory to
`PATH`. The test-pattern transfer only needs Prism. Install FFmpeg for video
import and `ffplay` for playback when you reach those steps.

<a id="2-exchange-identities"></a>

## Pair the computers

On both computers, run `prism identity show`. Exchange the printed **public keys** with the other operator. Keep the identity files on their original computers.

On the receiver, replace `SENDER_PUBLIC_KEY` with the sender's key. On the sender, use `RECEIVER_PUBLIC_KEY` from the receiver.

```sh
# Receiver
prism pair --peer-pub SENDER_PUBLIC_KEY

# Sender
prism pair --peer-pub RECEIVER_PUBLIC_KEY
```

Compare the six-digit codes with the other operator. Once they match, replace `CODE` with that code and save both peer names:

```sh
# Receiver
prism pair --save camera --peer-pub SENDER_PUBLIC_KEY --confirm CODE

# Sender
prism pair --save studio --peer-pub RECEIVER_PUBLIC_KEY --confirm CODE
```

<a id="3-receive-on-one-machine"></a>
<a id="4-discover-and-send"></a>
<a id="8-verify-that-the-picture-arrived"></a>

## Send a test pattern

On each computer, open a terminal in a fresh working directory under
`visual-test-out/`. Start the receiver first. If a firewall asks, allow
UDP port `5290` on the receiver's local network.

```sh
prism recv --bind 0.0.0.0:5290 --from camera --codec t4 --frames 60 --output received.pxv
```

On the sender, replace `RECEIVER_IP` with the receiver's LAN IPv4 address:

```sh
prism send --to studio --peer RECEIVER_IP:5290 --codec t4 --synthetic --frames 60
```

Look for `received 60 frames` on the receiver. Run `prism info received.pxv` to inspect the recording or `prism play received.pxv` to watch it with `ffplay`.

To find the receiver by name, add `--advertise studio` to the receiver command. Run `prism discover` on the sender, then omit `--peer RECEIVER_IP:5290` from the sender command. Use the explicit address if discovery fails or shows multiple receivers with the same name.

<a id="lossless-t4-with-an-nv12-source"></a>

## Send a video file

Put a video file named `source.mp4` in the sender's working directory.
Convert it to a 60 fps Prism recording, start the receiver, then send the
converted file.

```sh
# Sender: prepare the clip first
prism pack --input source.mp4 --output source.pxv --fps 60

# Receiver: start listening
prism recv --bind 0.0.0.0:5290 --from camera --codec t4 --fps 60 --output clip.pxv

# Sender: replace RECEIVER_IP as before
prism send --to studio --peer RECEIVER_IP:5290 --codec t4 --input source.pxv
```

Play `clip.pxv` on the receiver with `prism play clip.pxv`.

If your workflow uses NV12, add `--pix-format nv12` to `pack`, `send`, and `recv`. Both peers must use the same format and frame rate. A video converted by `pack` is scaled to 1920×1080 as needed.

<a id="6-obs-over-srt"></a>
<a id="7-ffmpeg-over-rtp"></a>
<a id="obs-sends-to-prism"></a>
<a id="prism-sends-to-obs"></a>
<a id="ffmpeg-sends-to-prism"></a>
<a id="prism-sends-to-ffmpeg-or-vlc"></a>

## Connect OBS or FFmpeg

Use the bridge guide to [send from OBS](bridge.md#obs-sends-to-prism), [watch in OBS](bridge.md#prism-sends-to-obs), [send from FFmpeg](bridge.md#ffmpeg-sends-to-prism), or [watch in FFplay or VLC](bridge.md#prism-sends-to-ffmpeg-or-vlc). See [interop results](interop-compatibility.md) for the setups exercised so far.

<a id="5-check-the-machine"></a>
<a id="matching-settings-across-a-prism-link"></a>

## Troubleshooting

| If you see | Try this |
| --- | --- |
| A connection timeout | Confirm the receiver is listening first, check its IP and UDP port, and compare the paired public keys. |
| `P3_ERR_NEGOTIATION` | Match `--codec`, `--pix-format`, and `--fps` on both ends. |
| No receiver in `prism discover` | Start the receiver with `--advertise`, or send to its IP directly. |
| Missing frames on Linux, even in the local self-test | Ask your administrator to check whether Linux allows a 4 MiB UDP receive buffer. |
| A bridge dependency error | Run `prism doctor` to see which FFmpeg features are available. For SRT, install an FFmpeg build with `libsrt`. |
