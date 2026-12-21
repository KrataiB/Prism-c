#!/usr/bin/env bash
# Visual end-to-end test: send frames over Prism/UDP on loopback, receive
# them into a file, verify the frame count, then open the result so a human
# can see the moving test pattern with their own eyes.
#
# Usage:
#   tools/visual-test.sh [--input FILE.mp4|.pxv] [--codec t4|auto|hevc422|h264]
#                        [--frames N] [--drop-rate P] [--release]
#                        [--no-play] [--no-open]
#
# Output (kept for inspection): visual-test-out/loopback.XXXXXX/
#   received.pxv   lossless received frames (verify with: prism info)
#   received.mp4   H.264 copy for any regular video player
#   frame.png      one received frame as a still image
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BIN="$ROOT/target/debug/prism"
PROFILE=debug
INPUT=""
CODEC="t4"
FRAMES=60
DROP_RATE="0"
PLAY=1
OPEN_IMAGE=1

while [ $# -gt 0 ]; do
  case "$1" in
    --input) INPUT="$2"; shift 2 ;;
    --codec) CODEC="$2"; shift 2 ;;
    --frames) FRAMES="$2"; shift 2 ;;
    --drop-rate) DROP_RATE="$2"; shift 2 ;;
    --release) PROFILE=release; BIN="$ROOT/target/release/prism"; shift ;;
    --no-play) PLAY=0; shift ;;
    --no-open) OPEN_IMAGE=0; shift ;;
    *) echo "unknown argument: $1" >&2; exit 2 ;;
  esac
done

RECV_PID=""

cleanup() {
  if [ -n "$RECV_PID" ] && kill -0 "$RECV_PID" 2>/dev/null; then
    kill "$RECV_PID" 2>/dev/null || true
  fi
}
trap cleanup EXIT

for tool in ffmpeg ffprobe; do
  command -v "$tool" >/dev/null 2>&1 || {
    echo "error: $tool not found in PATH (install ffmpeg first)" >&2
    exit 1
  }
done

if [ ! -x "$BIN" ]; then
  echo "building prism-cli ($PROFILE)..."
  (cd "$ROOT" && cargo build -p prism-cli --profile "$PROFILE")
fi

mkdir -p "$ROOT/visual-test-out"
OUT="$(mktemp -d "$ROOT/visual-test-out/loopback.XXXXXX")"
echo "test output: $OUT"

# Pick a free loopback UDP port.
PORT="$(python3 -c 'import socket; s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1]); s.close()')"

pub_of() { # pub_of KEYFILE
  "$BIN" identity show --key-file "$1" | awk '/public key:/{print $3}'
}
TX_KEY="$OUT/tx.key"
RX_KEY="$OUT/rx.key"
TX_PUB="$(pub_of "$TX_KEY")"
RX_PUB="$(pub_of "$RX_KEY")"
echo "tx public: $TX_PUB"
echo "rx public: $RX_PUB"

echo "starting receiver on 127.0.0.1:$PORT (codec=$CODEC, frames=$FRAMES)..."
"$BIN" recv --bind "127.0.0.1:$PORT" --peer-pub "$TX_PUB" --key-file "$RX_KEY" \
  --output "$OUT/received.pxv" --frames "$FRAMES" --codec "$CODEC" \
  >"$OUT/recv.log" 2>&1 &
RECV_PID=$!
sleep 1
if ! kill -0 "$RECV_PID" 2>/dev/null; then
  echo "error: receiver exited early:" >&2
  cat "$OUT/recv.log" >&2
  exit 1
fi

echo "sending..."
if [ -n "$INPUT" ]; then
  "$BIN" send --peer "127.0.0.1:$PORT" --peer-pub "$RX_PUB" --key-file "$TX_KEY" \
    --codec "$CODEC" --input "$INPUT" --drop-rate "$DROP_RATE" | tail -2
else
  "$BIN" send --peer "127.0.0.1:$PORT" --peer-pub "$RX_PUB" --key-file "$TX_KEY" \
    --codec "$CODEC" --synthetic --frames "$FRAMES" --drop-rate "$DROP_RATE" | tail -2
fi

echo "waiting for receiver..."
for _ in $(seq 1 60); do
  kill -0 "$RECV_PID" 2>/dev/null || break
  sleep 1
done
if kill -0 "$RECV_PID" 2>/dev/null; then
  echo "error: receiver did not finish within 60s:" >&2
  cat "$OUT/recv.log" >&2
  exit 1
fi
wait "$RECV_PID"
RECV_PID=""

GOT="$("$BIN" info "$OUT/received.pxv" | awk '/^frames:/{print $2}')"
echo "received frames: $GOT/$FRAMES"
if [ "$GOT" != "$FRAMES" ]; then
  echo "FAIL: frame count mismatch (see $OUT/recv.log)" >&2
  exit 1
fi

MID=$((FRAMES / 2))
# A .pxv file is a 32-byte header followed by per-frame records of
# (u32 pts prefix + raw yuv422p payload); ffmpeg's rawvideo demuxer cannot
# skip those prefixes, so strip them with python before piping to ffmpeg.
strip_pxv_prefixes() {
  python3 -c '
import os, struct, sys
src, dst = sys.stdin.buffer, sys.stdout.buffer
hdr = src.read(32)
count, frame_bytes = struct.unpack(">II", hdr[16:24])
try:
    for _ in range(count):
        src.read(4)
        dst.write(src.read(frame_bytes))
except BrokenPipeError:
    # ffmpeg exits early once it has the frame(s) it needs; that is fine.
    os.dup2(os.open(os.devnull, os.O_WRONLY), sys.stdout.fileno())
'
}
strip_pxv_prefixes <"$OUT/received.pxv" | ffmpeg -v error -f rawvideo \
  -pixel_format yuv422p -video_size 1920x1080 -framerate 60 -i pipe:0 \
  -vf "select='eq(n\,$MID)'" -frames:v 1 -y "$OUT/frame.png"
strip_pxv_prefixes <"$OUT/received.pxv" | ffmpeg -v error -f rawvideo \
  -pixel_format yuv422p -video_size 1920x1080 -framerate 60 -i pipe:0 \
  -c:v libx264 -preset veryfast -crf 20 -pix_fmt yuv420p -y "$OUT/received.mp4"

echo
echo "PASS: $GOT/$FRAMES frames received over UDP"
echo "  lossless file : $OUT/received.pxv"
echo "  playable video: $OUT/received.mp4"
echo "  still frame   : $OUT/frame.png"
echo "  receiver log  : $OUT/recv.log"

if [ "$PLAY" = "1" ]; then
  # Open the playable copy with the OS default player (non-blocking).
  # `prism play` is deliberately not used here: ffplay loops the raw pipe
  # indefinitely and would hang this script.
  echo "opening received.mp4 in the default player (moving colour bars = synthetic input)..."
  if command -v open >/dev/null 2>&1; then
    open "$OUT/received.mp4" || echo "note: could not open a player, play received.mp4 manually"
  elif command -v xdg-open >/dev/null 2>&1; then
    xdg-open "$OUT/received.mp4" || echo "note: could not open a player, play received.mp4 manually"
  else
    echo "note: no player launcher found, play received.mp4 manually"
  fi
fi

if [ "$OPEN_IMAGE" = "1" ]; then
  if command -v open >/dev/null 2>&1; then
    open "$OUT/frame.png" || true
  elif command -v xdg-open >/dev/null 2>&1; then
    xdg-open "$OUT/frame.png" || true
  fi
fi
