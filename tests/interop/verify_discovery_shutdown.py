"""Check DNS-SD withdrawal after Ctrl-C using the macOS DNS-SD client."""

import argparse
import contextlib
import os
import pathlib
import select
import signal
import socket
import subprocess
import tempfile
import time
import uuid


def observe(browser, name, kind, timeout):
    deadline = time.monotonic() + timeout
    data = b""
    while time.monotonic() < deadline:
        if not select.select([browser.stdout], [], [], .2)[0]:
            continue
        raw = os.read(browser.stdout.fileno(), 65536)
        if not raw:
            break
        data += raw
        lines = data.decode(errors="replace").splitlines()
        for line in lines:
            if kind in line.split() and name in line:
                print(line, flush=True)
                return
    raise RuntimeError(f"Missing DNS-SD {kind} for {name}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("prism", type=pathlib.Path)
    args = parser.parse_args()
    prism = args.prism.resolve()
    name = "prism-interrupt-" + uuid.uuid4().hex[:8]
    with tempfile.TemporaryDirectory(prefix="prism-mdns-") as directory, contextlib.ExitStack() as stack:
        root = pathlib.Path(directory)

        def start(cmd):
            proc = subprocess.Popen(cmd, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
            stack.enter_context(proc.stdout)

            def cleanup():
                if proc.poll() is None:
                    proc.kill()
                proc.wait(timeout=3)

            stack.callback(cleanup)
            return proc

        keys = subprocess.check_output(
            [prism, "identity", "init", "--key-file", root / "peer.key"], text=True, timeout=5
        )
        public = next(line.split()[-1] for line in keys.splitlines() if line.startswith("public key:"))
        browser = start(["/usr/bin/dns-sd", "-B", "_prism-udp._udp", "local."])
        with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as sock:
            sock.bind(("0.0.0.0", 0))
            port = sock.getsockname()[1]
        receiver = start([
            prism, "recv", "--advertise", name, "--bind", f"0.0.0.0:{port}",
            "--peer-pub", public, "--key-file", root / "receiver.key", "--codec", "lossless",
        ])
        observe(browser, name, "Add", 5)
        started = time.monotonic()
        receiver.send_signal(signal.SIGINT)
        output, _ = receiver.communicate(timeout=1.5)
        status = receiver.returncode
        if status != 1 or b"receiver interrupted" not in output:
            raise RuntimeError(f"Receiver exit {status}: {output.decode(errors='replace')}")
        observe(browser, name, "Rmv", 2)
        with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as sock:
            sock.bind(("0.0.0.0", port))
        print(f"receiver: exit 1, withdrawal, port reusable in {time.monotonic() - started:.3f} s")


if __name__ == "__main__":
    main()
