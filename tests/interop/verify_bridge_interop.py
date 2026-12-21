"""Verify numbered H.264 pictures and 90 kHz timing through the Prism CLI."""

import argparse
import contextlib
import json
import os
import pathlib
import select
import signal
import socket
import struct
import subprocess
import tempfile
import threading
import time


RTP_RECEIVE_BUFFER = 2 * 1024 * 1024


def free_addresses(edge):
    with contextlib.ExitStack() as reserved:
        def address(rtp=False):
            while True:
                with contextlib.ExitStack() as candidate:
                    video = candidate.enter_context(socket.socket(socket.AF_INET, socket.SOCK_DGRAM))
                    video.bind(("127.0.0.1", 0))
                    port = video.getsockname()[1]
                    if rtp:
                        if port % 2:
                            continue
                        control = candidate.enter_context(socket.socket(socket.AF_INET, socket.SOCK_DGRAM))
                        try:
                            control.bind(("127.0.0.1", port + 1))
                        except OSError:
                            continue
                    reserved.enter_context(candidate.pop_all())
                    return f"127.0.0.1:{port}"

        return address(), address(edge == "rtp"), address(edge == "rtp")


class RtpRelay:
    def __init__(self, port):
        while True:
            self.rtp = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
            self.rtcp = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
            # FFmpeg can release several queued pictures in one probe burst.
            self.rtp.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, RTP_RECEIVE_BUFFER)
            self.rtp.bind(("127.0.0.1", 0))
            self.port = self.rtp.getsockname()[1]
            try:
                self.rtcp.bind(("127.0.0.1", self.port + 1))
                break
            except OSError:
                self.rtp.close()
                self.rtcp.close()
        self.dest = ("127.0.0.1", port)
        self.timestamps = []
        self.marker_times = []
        self.rtcp_types = []
        self.stopped = threading.Event()
        self.thread = threading.Thread(target=self.forward)

    def __enter__(self):
        self.thread.start()
        return self

    def __exit__(self, *error):
        self.stopped.set()
        self.thread.join()
        self.rtp.close()
        self.rtcp.close()

    def forward(self):
        while not self.stopped.is_set():
            readable, _, _ = select.select([self.rtp, self.rtcp], [], [], .02)
            # RTCP BYE must not overtake media already queued at the relay.
            if self.rtp in readable:
                readable = [self.rtp]
            for sock in readable:
                payload, origin = sock.recvfrom(65536)
                if sock is self.rtp:
                    if len(payload) >= 12 and payload[1] & 128:
                        self.timestamps.append(struct.unpack_from("!I", payload, 4)[0])
                        self.marker_times.append(time.monotonic_ns())
                    sock.sendto(payload, self.dest)
                else:
                    offset = 0
                    while offset + 4 <= len(payload):
                        kind = payload[offset + 1]
                        self.rtcp_types.append(kind)
                        length = 4 * (1 + struct.unpack_from("!H", payload, offset + 2)[0])
                        offset += length
                    if origin[1] != self.dest[1] + 1:
                        sock.sendto(payload, (self.dest[0], self.dest[1] + 1))


def main():
    parser = argparse.ArgumentParser(description="Check Prism/FFmpeg bridge frame numbering and timing on loopback.")
    parser.add_argument("prism", type=pathlib.Path)
    parser.add_argument("ffmpeg")
    parser.add_argument("ffprobe")
    parser.add_argument("edge", choices=("srt", "rtp"))
    parser.add_argument("--frames", type=int, default=600)
    parser.add_argument("--export", action="store_true")
    parser.add_argument("--mp4", action="store_true",
                        help="verify CLI H.264 remux into MP4 on an ingest-only run")
    parser.add_argument("--direct-rtp", action="store_true",
                        help="send export RTP directly to FFmpeg without the capture relay")
    args = parser.parse_args()
    if not 1 <= args.frames <= 2048:
        parser.error("--frames must fit the 11-bit visual frame number")
    if args.direct_rtp and (args.edge != "rtp" or not args.export):
        parser.error("--direct-rtp requires rtp --export")
    if args.mp4 and args.export:
        parser.error("--mp4 requires ingest without --export")
    prism = str(args.prism.resolve())
    ff = [args.ffmpeg, "-hide_banner", "-loglevel", "error", "-nostdin"]
    frames = str(args.frames)

    with tempfile.TemporaryDirectory(prefix="prism-bridge-check-") as directory:
        root = pathlib.Path(directory)
        source = root / "source.ts"
        output = root / ("received.ts" if args.export else "received.mp4" if args.mp4 else "received.h264")
        key1, key2 = root / "sender.key", root / "receiver.key"

        def public(key):
            out = subprocess.check_output(
                [prism, "identity", "init", "--key-file", key], text=True, timeout=5
            )
            return next(line.split()[-1] for line in out.splitlines()
                        if line.startswith("public key:"))

        pub1, pub2 = public(key1), public(key2)
        overlay = (
            "nullsrc=s=1920x16:r=60,geq=lum='16+219*mod(floor(N/pow(2,min(10,floor(X/8)))),2)'"
            ":cb=128:cr=128[code];testsrc2=s=1920x1064:r=60[main];[code][main]vstack"
        )
        encode = ["-f", "lavfi", "-i", overlay, "-frames:v", frames,
                  "-threads", "4", "-c:v", "libx264", "-preset", "ultrafast", "-tune",
                  "zerolatency", "-pix_fmt", "yuv420p", "-g", "60", "-crf", "26",
                  "-maxrate", "12M", "-bufsize", "4M"]
        subprocess.run(ff + encode + ["-f", "mpegts", source], check=True, timeout=35)

        prism_addr, source_addr, sink_addr = free_addresses(args.edge)
        source_sdp, sink_sdp = root / "source.sdp", root / "sink.sdp"
        export_sdp = root / "export.sdp"
        source_url = f"{args.edge}://{source_addr}"
        sink_url = f"{args.edge}://{sink_addr}"
        media = ["-map", "0:v:0", "-c:v", "copy"]
        endpoint = ["--ffmpeg", args.ffmpeg, "--pix-format", "nv12"]
        count = ["--frames", frames]
        expect_bye = args.edge == "rtp" and not args.export
        with contextlib.ExitStack() as workers, contextlib.ExitStack() as stack:
            jobs = {}
            source_relay = sink_relay = None
            if args.edge == "rtp":
                source_relay = stack.enter_context(RtpRelay(int(source_addr.split(":")[1])))
                external_source_url = f"rtp://127.0.0.1:{source_relay.port}?pkt_size=1200"
                if args.export:
                    if not args.direct_rtp:
                        sink_relay = stack.enter_context(RtpRelay(int(sink_addr.split(":")[1])))
                        sink_url = f"rtp://127.0.0.1:{sink_relay.port}"
                    sink_url += "?pkt_size=1200"

            def start(name, command, stdin=None):
                log = stack.enter_context(open(root / f"{name}.log", "w+"))
                child = subprocess.Popen(command, stdin=stdin, stdout=log, stderr=log, start_new_session=True)

                def cleanup():
                    if child.poll() is None:
                        with contextlib.suppress(ProcessLookupError):
                            os.killpg(child.pid, signal.SIGKILL)
                    child.wait()

                stack.callback(cleanup)
                jobs[name] = child, log
                return child

            if args.edge == "rtp":
                subprocess.run(
                    ff + ["-i", source, *media, "-frames:v", "1", "-f", "rtp",
                          "-sdp_file", source_sdp, source_url + "?pkt_size=1200"],
                    stdout=subprocess.DEVNULL, check=True, timeout=5,
                )

            if args.export:
                if args.edge == "rtp":
                    sink_sdp.write_text(
                        "v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=Prism test\r\n"
                        f"c=IN IP4 127.0.0.1\r\nt=0 0\r\nm=video {sink_addr.split(':')[1]}"
                        " RTP/AVP 96\r\na=rtpmap:96 H264/90000\r\n"
                    )
                    start("sink", ff + ["-protocol_whitelist", "file,udp,rtp",
                                        "-listen_timeout", "3", "-buffer_size", str(RTP_RECEIVE_BUFFER),
                                        "-i", sink_sdp,
                                        *media, "-frames:v", frames, output])
                else:
                    start("sink", ff + ["-rw_timeout", "5000000", "-i",
                                        sink_url + "?mode=listener&latency=120000",
                                        *media, "-frames:v", frames, output])
                start("export", [prism, "bridge", "export", "--bind", prism_addr,
                                 "--key-file", key2, "--peer-pub", pub1, "--peer", prism_addr,
                                 "--url", sink_url + ("?mode=caller" if args.edge == "srt" else ""),
                                 *endpoint, *count, *(["--sdp", export_sdp] if args.edge == "rtp" else [])])
            else:
                start("receiver", [prism, "recv", "--bind", prism_addr, "--key-file", key2,
                                   "--peer-pub", pub1, "--codec", "h264", "--output", output,
                                   *([] if expect_bye else count)])

            if args.edge == "srt":
                source_child = start(
                    "source",
                    ff + ["-f", "data", "-raw_packet_size", "1316", "-i", "pipe:0",
                          "-map", "0:0", "-c", "copy", "-flush_packets", "1", "-f", "data",
                          source_url + "?mode=listener&latency=120000&linger=2&pkt_size=1316"],
                    stdin=subprocess.PIPE,
                )

                source_errors = []

                def send_ts():
                    payload = source.read_bytes()
                    null_packet = b"\x47\x1f\xff\x10" + b"\xff" * 184
                    payload += null_packet * (-(len(payload) // 188) % 7)
                    burst = 8 * 1316
                    origin = time.monotonic()
                    try:
                        with source_child.stdin as pipe:
                            for offset in range(0, len(payload), burst):
                                pipe.write(payload[offset:offset+burst])
                                pipe.flush()
                                # Rebase after the SRT listener opens and unblocks the pipe.
                                if offset < 128 * 1024:
                                    origin = time.monotonic() - offset / len(payload) * args.frames / 60
                                deadline = origin + offset / len(payload) * args.frames / 60
                                time.sleep(max(0, deadline - time.monotonic()))
                            time.sleep(.5)
                    except OSError as error:
                        source_errors.append(error)

                source_thread = threading.Thread(target=send_ts)
                source_thread.start()
                workers.callback(source_thread.join)
            time.sleep(.4)
            start("ingest", [prism, "bridge", "ingest", "--url", source_url, "--key-file", key1,
                             "--peer-pub", pub2, "--peer", prism_addr, *endpoint,
                             *([] if expect_bye else count),
                             *(["--sdp", source_sdp] if args.edge == "rtp" else [])])
            time.sleep(.5)
            if args.edge == "rtp":
                # FFmpeg 6.1 uses a half-second burst when the value is unset or zero.
                start("source", ff + ["-re", "-readrate_initial_burst", "0.001",
                                      "-i", source, *media, "-f", "rtp",
                                      *(["-rtpflags", "send_bye"] if expect_bye else []),
                                      external_source_url])

            good = True
            deadline = time.monotonic() + args.frames / 60 + 15
            for name, (child, log) in jobs.items():
                try:
                    status = child.wait(timeout=max(0.1, deadline - time.monotonic()))
                except subprocess.TimeoutExpired:
                    status = "timeout"
                log.seek(0)
                print(name, status, log.read()[-800:].strip(), flush=True)
                good &= status == 0
        if args.edge == "srt" and source_errors:
            print(f"SRT fixture write failed: {source_errors[0]}", flush=True)
            good = False

        def hashes(path):
            result = subprocess.check_output(
                ff + ["-xerror", "-err_detect", "explode", "-i", path,
                      "-map", "0:v:0", "-f", "framemd5", "-"],
                text=True, timeout=25,
            )
            return [line.split(",")[-1].strip() for line in result.splitlines()
                    if line and not line.startswith("#")]

        def picture_numbers(path):
            pixels = subprocess.check_output(
                ff + ["-i", path, "-vf", "crop=88:16:0:0,extractplanes=y",
                      "-fps_mode", "passthrough", "-f", "rawvideo", "-"],
                timeout=25,
            )
            size = 88 * 16
            assert len(pixels) % size == 0
            return [sum((pixels[offset + 8 * 88 + 8 * bit + 4] > 128) << bit
                        for bit in range(11)) for offset in range(0, len(pixels), size)]

        if not output.exists():
            print("Receiver did not create output", flush=True)
            return 1
        info = json.loads(subprocess.check_output(
            [args.ffprobe, "-v", "error", "-select_streams", "v:0", "-show_streams",
             "-show_frames", "-show_entries",
             "stream=codec_name,width,height,avg_frame_rate,time_base:frame=pts", "-of", "json", output],
            text=True, timeout=20,
        ))
        expected, actual = hashes(source)[:args.frames], hashes(output)
        numbers = picture_numbers(output)
        first_wrong_number = next((i for i, number in enumerate(numbers) if number != i), None)
        first_mismatch = next((i for i, (a, b) in enumerate(zip(expected, actual)) if a != b), None)
        pts = [f["pts"] for f in info["frames"] if "pts" in f]
        deltas = sorted({b-a for a, b in zip(pts, pts[1:])})
        stream = info["streams"][0]
        print(f"stream: {stream['width']}x{stream['height']} {stream['avg_frame_rate']}; "
              f"decoded: {len(actual)}/{len(expected)}; first differing hash: {first_mismatch}; "
              f"first incorrect frame number: {first_wrong_number}; "
              f"unique pictures: {len(set(actual))}; PTS count: {len(pts)}, steps: {deltas}")
        print(f"source frame numbers: {picture_numbers(source)[:10]}; "
              f"received frame numbers: {numbers[:10]}, last: {numbers[-5:]}; PTS start: {pts[:5]}")
        correct = (good and actual == expected and len(actual) == args.frames
                   and numbers == list(range(args.frames))
                   and len(set(actual)) == args.frames and stream["width"] == 1920
                   and stream["height"] == 1080)
        if args.export:
            correct &= stream["avg_frame_rate"] == "60/1" and len(pts) == args.frames
        if args.mp4:
            tb_num, tb_den = map(int, stream["time_base"].split("/"))
            correct &= (stream["codec_name"] == "h264" and stream["avg_frame_rate"] == "60/1"
                        and len(pts) == args.frames
                        and len(deltas) == int(args.frames > 1)
                        and all(step * tb_num * 60 == tb_den for step in deltas))
        if source_relay:
            def rtp_steps(relay):
                return [((b - a) & 0xffffffff) for a, b in zip(relay.timestamps, relay.timestamps[1:])]
            print(f"source RTP: {len(source_relay.timestamps)} markers, "
                  f"steps {sorted(set(rtp_steps(source_relay)))}, RTCP {sorted(set(source_relay.rtcp_types))}")
            correct &= (len(source_relay.timestamps) == args.frames
                        and rtp_steps(source_relay) == [1500] * (args.frames - 1)
                        and 200 in source_relay.rtcp_types)
            if expect_bye:
                correct &= 203 in source_relay.rtcp_types
            if sink_relay:
                print(f"export RTP: {len(sink_relay.timestamps)} markers, "
                      f"steps {sorted(set(rtp_steps(sink_relay)))}, RTCP {sorted(set(sink_relay.rtcp_types))}")
                correct &= (len(sink_relay.timestamps) == args.frames and
                            rtp_steps(sink_relay) == rtp_steps(source_relay)[:args.frames-1]
                            and 200 in sink_relay.rtcp_types and 203 not in sink_relay.rtcp_types)
                spans = sorted((end - start) / 1e6 for start, end in
                               zip(source_relay.marker_times, sink_relay.marker_times))
                if len(spans) == args.frames:
                    print(f"RTP marker transit: p50 {spans[len(spans)//2]:.2f} ms, "
                          f"p95 {spans[(95*len(spans)+99)//100-1]:.2f} ms")
            if args.export:
                sdp_port = sink_relay.port if sink_relay else sink_addr.split(":")[1]
                generated_sdp = export_sdp.read_text()
                assert f"m=video {sdp_port} RTP/AVP 96" in generated_sdp
                assert "c=IN IP4 127.0.0.1" in generated_sdp
                assert "a=rtpmap:96 H264/90000" in generated_sdp
        elif args.export:
            correct &= deltas == ([1500] if args.frames > 1 else [])
        return 0 if correct else 1


if __name__ == "__main__":
    raise SystemExit(main())
