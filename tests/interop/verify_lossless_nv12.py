#!/usr/bin/env python3
"""Verify lossless NV12 CLI recording, source PTS, and FFmpeg import on loopback."""

import argparse
import json
import os
from pathlib import Path
import select
import signal
import socket
import struct
import subprocess
import tempfile
import time


WIDTH, HEIGHT = 1920, 1080
FRAME_BYTES = WIDTH * HEIGHT * 3 // 2
PTS = (913, 3021, 4078, 7117)
LOSSLESS_NV12 = ["--codec", "lossless", "--pix-format", "nv12"]


def run(*args, **kwargs):
    return subprocess.run(args, capture_output=True, timeout=30, check=True, **kwargs).stdout


def identity(prism, key):
    output = run(prism, "identity", "init", "--key-file", key, text=True)
    return next(line.split()[-1] for line in output.splitlines() if line.startswith("public key:"))


def read_recording(path):
    data = path.read_bytes()
    magic, version, fmt, flags, w, h, num, den, count, size, reserved = struct.unpack(
        ">4sHBBHHHHII8s", data[:32]
    )
    assert (magic, version, fmt, flags, w, h) == (b"PXV1", 1, 2, 0, WIDTH, HEIGHT)
    assert (num, den, count, size, reserved) == (60, 1, len(PTS), FRAME_BYTES, bytes(8))
    assert len(data) == 32 + count * (4 + size)
    records = [data[off:off + 4 + size] for off in range(32, len(data), 4 + size)]
    assert tuple(struct.unpack(">I", rec[:4])[0] for rec in records) == PTS
    return b"".join(rec[4:] for rec in records)


def listen(prism, key, peer, *args):
    return subprocess.Popen(
        [prism, "recv", "--bind", "127.0.0.1:0", "--key-file", key, "--peer-pub", peer,
         *LOSSLESS_NV12, *args],
        stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
    )


def wait_for_line(proc, prefix):
    output = b""
    deadline = time.monotonic() + 5
    while True:
        remaining = deadline - time.monotonic()
        if remaining <= 0 or not select.select([proc.stdout], [], [], remaining)[0]:
            break
        chunk = os.read(proc.stdout.fileno(), 4096)
        if not chunk:
            break
        output += chunk
        for line in output.split(b"\n")[:-1]:
            if line.startswith(prefix):
                return line.decode()
    raise AssertionError(f"Receiver did not print {prefix!r}: {output!r}")


def listening_address(proc):
    return wait_for_line(proc, b"listening on ").split()[-1]


def reap(proc):
    if proc.poll() is None:
        proc.kill()
    proc.communicate(timeout=5)


def packed_source(prism, ffmpeg, root):
    source = root / "source.nut"
    packed = root / "source.pxv"
    time_expression = str(PTS[-1])
    for index, pts in reversed(list(enumerate(PTS[:-1]))):
        time_expression = f"if(eq(N,{index}),{pts},{time_expression})"
    run(
        ffmpeg, "-v", "error", "-f", "lavfi", "-i", "testsrc2=size=1920x1080:rate=60",
        "-frames:v", str(len(PTS)), "-vf", f"settb=1/90000,setpts='{time_expression}'",
        "-c:v", "ffv1", "-enc_time_base", "1:90000", "-fps_mode", "passthrough", source,
    )
    run(prism, "pack", "--input", source, "--output", packed, "--pix-format", "nv12", "--fps", "60")
    oracle = run(
        ffmpeg, "-v", "error", "-i", source, "-map", "0:v:0", "-vf", "scale=1920:1080",
        "-pix_fmt", "nv12", "-fps_mode", "passthrough", "-f", "rawvideo", "pipe:1",
    )
    assert read_recording(packed) == oracle, "PXV payload differs from FFmpeg raw NV12"
    uv = oracle[WIDTH * HEIGHT:FRAME_BYTES]
    assert any(u != v for u, v in zip(uv[::2], uv[1::2])), "chroma planes must differ"
    assert b"PXV1 (nv12 8-bit 4:2:0)" in run(prism, "info", packed)
    print(f"pack/info: {len(PTS)} frames and original PTS, {len(oracle):,} sample bytes match FFmpeg")

    ffplay = root / "ffplay"
    ffplay.write_text(
        "#!/usr/bin/env python3\n"
        "import os, pathlib, sys\n"
        "assert sys.argv[sys.argv.index('-pixel_format') + 1] == os.environ['PLAYBACK_FORMAT']\n"
        "assert sys.argv[sys.argv.index('-video_size') + 1] == '1920x1080'\n"
        "pathlib.Path(os.environ['PLAYBACK_CAPTURE']).write_bytes(sys.stdin.buffer.read())\n"
    )
    ffplay.chmod(0o755)
    playback = root / "playback.nv12"
    env = {**os.environ, "PATH": f"{root}{os.pathsep}{os.environ['PATH']}",
           "PLAYBACK_CAPTURE": str(playback), "PLAYBACK_FORMAT": "nv12"}
    run(prism, "play", packed, env=env)
    assert playback.read_bytes() == oracle, "play must forward the native NV12 layout"
    planar, repacked = root / "planar.pxv", root / "repacked.pxv"
    run(prism, "pack", "--input", packed, "--output", planar, "--pix-format", "i422")
    run(prism, "play", planar, env={**env, "PLAYBACK_FORMAT": "yuv422p"})
    planar_bytes = WIDTH * HEIGHT * 2
    planar_file = planar.read_bytes()
    planar_payload = b"".join(
        planar_file[offset + 4:offset + 4 + planar_bytes]
        for offset in range(32, len(planar_file), 4 + planar_bytes)
    )
    assert playback.read_bytes() == planar_payload, "play must forward the planar layout"
    run(prism, "pack", "--input", planar, "--output", repacked, "--pix-format", "nv12")
    assert repacked.read_bytes() == packed.read_bytes()
    print("play/repack: playback preserves both layouts, PXV conversion preserves PTS")
    return packed


def interrupt_receiver(receiver, address):
    receiver.send_signal(signal.SIGINT)
    result, _ = receiver.communicate(timeout=2)
    assert receiver.returncode == 1 and b"receiver interrupted" in result, result
    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as sock:
        sock.bind(("127.0.0.1", int(address.rsplit(":", 1)[1])))


def verify(prism, ffmpeg, root):
    source = packed_source(prism, ffmpeg, root)
    output = root / "received.pxv"
    tx, rx = root / "sender.key", root / "receiver.key"
    tx_pub, rx_pub = identity(prism, tx), identity(prism, rx)
    sender = [prism, "send", "--key-file", tx, "--peer-pub", rx_pub, "--input", source]
    wrong = subprocess.run(
        [*sender, "--peer", "127.0.0.1:9", "--codec", "lossless"],
        capture_output=True, timeout=5,
    )
    assert wrong.returncode == 1 and b"prism pack" in wrong.stderr, wrong.stderr
    stats = run(prism, "selftest", "--input", source, "--json", *LOSSLESS_NV12)
    result = json.loads(stats)
    assert result["frames_complete"] == len(PTS) and result["pts_errors"] == 0, result
    assert result["pixel_errors"] == 0, result
    receiver = listen(prism, rx, tx_pub, "--output", output, "--frames", str(len(PTS)))
    try:
        address = listening_address(receiver)
        run(*sender, "--peer", address, *LOSSLESS_NV12)
        result, _ = receiver.communicate(timeout=15)
        assert receiver.returncode == 0, result.decode()
        assert output.read_bytes() == source.read_bytes(), "UDP recording must match the source PXV"
    finally:
        reap(receiver)
    print(f"send/recv: {len(PTS)} frames match byte-for-byte across two CLI processes")

    receiver = listen(prism, rx, tx_pub)
    try:
        address = listening_address(receiver)
        interrupt_receiver(receiver, address)
    finally:
        reap(receiver)

    receiver = listen(prism, rx, tx_pub, "--fps", "1")
    try:
        address = listening_address(receiver)
        publisher = subprocess.Popen(
            [*sender, "--peer", address, *LOSSLESS_NV12, "--fps", "1"],
            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
        )
        try:
            wait_for_line(receiver, b"connected ")
            interrupt_receiver(receiver, address)
        finally:
            reap(publisher)
    finally:
        reap(receiver)
    print("receive cancellation: setup and connected receive interrupted, UDP ports reusable")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("prism", type=Path)
    parser.add_argument("--ffmpeg", default="ffmpeg")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="prism-lossless-nv12-") as directory:
        verify(args.prism.resolve(), args.ffmpeg, Path(directory))


if __name__ == "__main__":
    main()
