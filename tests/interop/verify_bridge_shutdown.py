"""Check bridge Ctrl-C exit, child reaping, and port reuse on POSIX."""

import argparse
import contextlib
import os
import pathlib
import signal
import socket
import subprocess
import tempfile
import time

from verify_bridge_interop import free_addresses


def udp_port():
    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


@contextlib.contextmanager
def running(command, **kwargs):
    with subprocess.Popen(command, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, **kwargs) as proc:
        try:
            yield proc
        finally:
            if proc.poll() is None:
                proc.kill()
                proc.wait(timeout=3)


def wait_for_pid(pid_file, proc):
    deadline = time.monotonic() + 3
    while time.monotonic() < deadline and proc.poll() is None:
        with contextlib.suppress(FileNotFoundError, ValueError):
            return int(pid_file.read_text())
        time.sleep(.01)
    raise AssertionError("FFmpeg did not start")


def assert_reaped(child):
    try:
        os.kill(child, 0)
    except ProcessLookupError:
        return
    raise AssertionError("FFmpeg still running")


def assert_port_reusable(address):
    host, port = address.split(":")
    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as sock:
        sock.bind((host, int(port)))


def verify_stalled_ingest(prism, ffmpeg, root, mock, sender_public, receiver_public, interrupt):
    receiver_key = root / "peer.key"
    sender_key = root / "bridge.key"
    receiver, rtp, _ = free_addresses("rtp")
    with running([
        prism, "recv", "--bind", receiver, "--codec", "h264",
        "--key-file", receiver_key, "--peer-pub", sender_public, "--frames", "1",
    ]) as rx:
        pid_file = root / ("interrupt-ingest" if interrupt else "stalled-ingest")
        with running([
            prism, "bridge", "ingest", "--ffmpeg", mock, "--url", f"rtp://{rtp}",
            "--key-file", sender_key, "--peer-pub", receiver_public, "--peer", receiver,
            "--pix-format", "nv12", "--frames", "1",
        ], env={**os.environ, "PRISM_TEST_CHILD_PID": str(pid_file)}) as bridge:
            child = wait_for_pid(pid_file, bridge)
            try:
                time.sleep(.25)
                start = time.monotonic()
                subprocess.run([
                    ffmpeg, "-v", "error", "-nostdin", "-re", "-f", "lavfi",
                    "-i", "testsrc2=s=1920x1080:r=60", "-frames:v", "60", "-threads", "4",
                    "-c:v", "libx264", "-preset", "ultrafast", "-tune", "zerolatency",
                    "-g", "1", "-f", "rtp", f"rtp://{rtp}?pkt_size=1200",
                ], stdout=subprocess.DEVNULL, check=True, timeout=4)
                if interrupt:
                    assert bridge.poll() is None, "bridge exited before Ctrl-C"
                    start = time.monotonic()
                    bridge.send_signal(signal.SIGINT)
                    output, _ = bridge.communicate(timeout=1.5)
                    message = b"bridge interrupted"
                else:
                    output, _ = bridge.communicate(timeout=6)
                    message = b"did not read RTP video"
                elapsed = time.monotonic() - start
                assert bridge.returncode == 1 and message in output, output
                assert_reaped(child)
                child = None
            finally:
                if child is not None:
                    with contextlib.suppress(ProcessLookupError):
                        os.kill(child, signal.SIGKILL)
        rx.communicate(timeout=3)
        assert rx.returncode == 1
        host, port = rtp.split(":")
        for address in (receiver, rtp, f"{host}:{int(port) + 1}"):
            assert_port_reusable(address)
        event = "Ctrl-C" if interrupt else "pipe timeout"
        print(f"active RTP ingest ({event}): exit 1 in {elapsed:.3f} s; "
              "stalled child reaped, ports reusable")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("prism", type=pathlib.Path)
    parser.add_argument("--ffmpeg", help="also exercise a blocked FFmpeg stdin with real RTP")
    args = parser.parse_args()
    prism = args.prism.resolve()
    with tempfile.TemporaryDirectory(prefix="prism-shutdown-") as tmp:
        root = pathlib.Path(tmp)
        def public_key(name):
            identity = subprocess.check_output([
                prism, "identity", "init", "--key-file", root / f"{name}.key",
            ], text=True, timeout=5)
            return next(line.split()[-1] for line in identity.splitlines()
                        if line.startswith("public key:"))

        public = public_key("peer")
        bridge_public = public_key("bridge")
        mock = root / "ffmpeg"
        mock.write_text(
            "#!/bin/sh\n"
            "printf '%s\\n' \"$$\" > \"$PRISM_TEST_CHILD_PID\"\n"
            "exec sleep 60\n"
        )
        mock.chmod(0o700)
        failures = []
        for direction in ("ingest", "export"):
            pid_file = root / direction
            port, peer_port, external = (udp_port() for _ in range(3))
            while len({port, peer_port, external}) != 3:
                port, peer_port, external = (udp_port() for _ in range(3))
            with running([
                prism, "bridge", direction, "--ffmpeg", mock,
                "--key-file", root / "bridge.key", "--peer-pub", public,
                "--bind", f"127.0.0.1:{port}", "--peer", f"127.0.0.1:{peer_port}",
                "--url", f"srt://127.0.0.1:{external}",
            ], env={**os.environ, "PRISM_TEST_CHILD_PID": str(pid_file)}) as proc:
                child = None
                try:
                    child = wait_for_pid(pid_file, proc)
                    started = time.monotonic()
                    proc.send_signal(signal.SIGINT)
                    try:
                        output, _ = proc.communicate(timeout=1.5)
                    except subprocess.TimeoutExpired:
                        failures.append(f"{direction}: Ctrl-C exceeded 1.5 s")
                        continue
                    assert proc.returncode == 1 and b"bridge interrupted" in output, output
                    assert_reaped(child)
                    child = None
                    assert_port_reusable(f"127.0.0.1:{port}")
                    print(f"{direction}: exit 1 in {time.monotonic() - started:.3f} s; "
                          "child reaped, port reusable")
                finally:
                    if proc.poll() is None:
                        proc.kill()
                        proc.wait(timeout=3)
                    if child is not None:
                        with contextlib.suppress(ProcessLookupError):
                            os.kill(child, signal.SIGKILL)
        if args.ffmpeg:
            for interrupt in (False, True):
                verify_stalled_ingest(
                    prism, args.ffmpeg, root, mock, bridge_public, public, interrupt
                )
        assert not failures, "\n".join(failures)


if __name__ == "__main__":
    main()
