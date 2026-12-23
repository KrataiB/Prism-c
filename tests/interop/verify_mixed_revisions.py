#!/usr/bin/env python3
"""Exchange literal PXV fixtures and locally generated identities across two Prism builds."""

import argparse
from dataclasses import dataclass
from pathlib import Path
import struct
import subprocess
import tempfile
import time


WIDTH, HEIGHT = 1920, 1080
PTS = (913, 2413, 3913, 5413)


@dataclass(frozen=True)
class PrismCli:
    path: Path
    codec: str
    planar_format: str
    planar_description: str

    def video_args(self, pixel_format):
        name = "nv12" if pixel_format == "nv12" else self.planar_format
        return ["--codec", self.codec, "--pix-format", name]

    def check_recording_info(self, recording, pixel_format):
        description = "nv12 8-bit 4:2:0" if pixel_format == "nv12" else self.planar_description
        output = run(self, "info", recording)
        metadata = dict(line.split(":", 1) for line in output.splitlines() if ":" in line)
        expected = {
            "format": f"PXV1 ({description})",
            "resolution": f"{WIDTH}x{HEIGHT}",
            "fps": "60/1 (60.000)",
            "frames": str(len(PTS)),
        }
        for field, value in expected.items():
            if metadata.get(field, "").strip() != value:
                raise RuntimeError(f"{self.path}: unexpected {field} in recording info:\n{output}")


def run(prism, *args):
    result = subprocess.run([prism.path, *args], capture_output=True, text=True, timeout=25)
    if result.returncode:
        raise RuntimeError(f"{prism.path} {args[0]} exited {result.returncode}: {result.stderr}")
    return result.stdout


def public_identity(prism, key, action):
    output = run(prism, "identity", action, "--key-file", key)
    return next(line.split()[-1] for line in output.splitlines() if line.startswith("public key:"))


def save_peer(prism, key, name, public_key, code):
    run(prism, "pair", "--key-file", key, "--peer-pub", public_key,
        "--save", name, "--confirm", code)


def source_recording(path, pixel_format):
    nv12 = pixel_format == "nv12"
    pixels = WIDTH * HEIGHT
    size = pixels * (3 if nv12 else 4) // 2
    with path.open("wb") as file:
        file.write(struct.pack(">4sHBBHHHHII8s", b"PXV1", 1, 2 if nv12 else 0, 0,
                               WIDTH, HEIGHT, 60, 1, len(PTS), size, bytes(8)))
        for index, pts in enumerate(PTS):
            file.write(struct.pack(">I", pts))
            bands = [bytes([32 + (row // 12 + index * 7) % 180]) * WIDTH
                     for row in range(HEIGHT)]
            file.writelines(bands)
            u, v = 80 + index, 162 - index
            if nv12:
                file.write(bytes([u, v]) * (pixels // 4))
            else:
                file.write(bytes([u]) * (pixels // 2))
                file.write(bytes([v]) * (pixels // 2))


def listening_address(receiver, log):
    deadline = time.monotonic() + 8
    while time.monotonic() < deadline:
        for line in log.read_text(errors="replace").splitlines():
            if line.startswith("listening on "):
                return line.rsplit(maxsplit=1)[1]
        if receiver.poll() is not None:
            break
        time.sleep(0.02)
    raise RuntimeError(f"Receiver did not bind:\n{log.read_text(errors='replace')}")


def exchange(sender, receiver, tx_key, rx_key, source, output, pixel_format):
    log = output.with_suffix(".log")
    with log.open("wb") as capture, subprocess.Popen(
        [receiver.path, "recv", "--bind", "127.0.0.1:0", "--key-file", rx_key, "--from", "sender",
         "--output", output, "--frames", str(len(PTS)), *receiver.video_args(pixel_format)],
        stdout=capture, stderr=subprocess.STDOUT,
    ) as process:
        try:
            address = listening_address(process, log)
            run(sender, "send", "--key-file", tx_key, "--to", "receiver", "--peer", address,
                "--input", source, *sender.video_args(pixel_format))
            if process.wait(timeout=12):
                raise RuntimeError(f"Receiver exited {process.returncode}:\n{log.read_text()}")
        finally:
            if process.poll() is None:
                process.kill()
                process.wait(timeout=5)
    if output.read_bytes() != source.read_bytes():
        raise RuntimeError(f"{pixel_format}: mixed-version recording differs")


def verify(reference, candidate, root):
    for direction, sender, receiver in (("reference to candidate", reference, candidate),
                                         ("candidate to reference", candidate, reference)):
        for peer in ("sender", "receiver"):
            (root / peer).mkdir(exist_ok=True)
        tx_key = root / "sender" / "identity.key"
        rx_key = root / "receiver" / "identity.key"
        tx_pub = public_identity(receiver, tx_key, "init")
        rx_pub = public_identity(sender, rx_key, "init")
        if public_identity(sender, tx_key, "show") != tx_pub:
            raise RuntimeError("Sender loaded a different identity")
        if public_identity(receiver, rx_key, "show") != rx_pub:
            raise RuntimeError("Receiver loaded a different identity")
        tx_code = run(receiver, "pair", "--key-file", tx_key, "--peer-pub", rx_pub).strip()
        rx_code = run(sender, "pair", "--key-file", rx_key, "--peer-pub", tx_pub).strip()
        if tx_code != rx_code:
            raise RuntimeError("Pairing confirmation differs between revisions")
        save_peer(receiver, tx_key, "receiver", rx_pub, rx_code)
        save_peer(sender, rx_key, "sender", tx_pub, tx_code)
        for pixel_format in ("nv12", "planar-422"):
            source = root / f"source-{pixel_format}.pxv"
            source_recording(source, pixel_format)
            output = root / f"output-{pixel_format}.pxv"
            output.unlink(missing_ok=True)
            exchange(sender, receiver, tx_key, rx_key, source, output, pixel_format)
            sender.check_recording_info(output, pixel_format)
            receiver.check_recording_info(output, pixel_format)
            print(f"{direction}, {pixel_format}: {len(PTS)} exact frames and PTS")
        for key in (tx_key, rx_key):
            key.unlink()
            key.with_name("peers.txt").unlink()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("reference", type=Path, help="Prism v0.2.0 CLI")
    parser.add_argument("candidate", type=Path, help="Prism CLI with descriptive names")
    args = parser.parse_args()
    reference = PrismCli(args.reference.resolve(), "t4", "yuv422p", "yuv422p 8-bit planar")
    candidate = PrismCli(args.candidate.resolve(), "lossless", "i422",
                         "i422 (8-bit planar YCbCr 4:2:2)")
    with tempfile.TemporaryDirectory(prefix="prism-mixed-revisions-") as directory:
        verify(reference, candidate, Path(directory))


if __name__ == "__main__":
    main()
