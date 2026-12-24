"""Run synthetic SDK endpoints in Actions. Only aggregate measurements go to stdout."""
import argparse
import heapq
import select
import socket
from collections import Counter
import json
from pathlib import Path
import os
import shutil
import subprocess
import sys
import tempfile
import time


STUDIO = ("studio", "studio225", "studio-high", "studio-high225")
WIRE_LIMIT = {**dict.fromkeys(STUDIO, 150), "avc":62, "hevc":50, "preview":3}


def require(ok, message):
    if not ok:
        raise RuntimeError(message)


FRAGMENT_WIDTHS = (1200, 1390, 1432, 4028, 8932)
LINKS = ("default", "1000", "2500", "5000", "10000")


def validate_frame_path(options, platform):
    require(options.fragment_bytes in FRAGMENT_WIDTHS, "unsupported fragment width")
    require(not options.studio_interleaving or options.mode in STUDIO,
            "cross-strip interleaving requires a Studio endpoint")
    require(options.frame_path == "packed" or (
        options.frame_path == "surface" and platform == "darwin"
        and options.mode in ("avc", "hevc", "preview")
    ), "surface timing requires macOS Live endpoints")


def budget(options):
    """Return nominal link and per-path pacing in decimal Mbps."""
    require(options.link in LINKS, "unknown link budget")
    if options.link == "default" and options.mode not in WIRE_LIMIT:
        # Preserve the historical Native codec default with no link claim.
        return None, 2500
    link = 1000 if options.link == "default" else int(options.link)
    paths = options.streams * options.viewers
    return link, link * 4 // (5 * paths)


def rows(path, tag, summary, viewers=1, viewer=0):
    previous = -1
    source_format = None
    require(0 <= viewer < viewers, "invalid viewer index")
    with path.open() as trace:
        for line in trace:
            require(tag not in summary, "data after resource summary")
            key, *fields = line.split()
            numbers = list(map(int, fields))
            if key == tag or (tag == "T" and key == "V"):
                require(tag == "T" or "L" not in summary, "data after receiver counters")
                if tag == "T":
                    require(source_format in (None, key), "mixed source formats")
                    source_format = key
                    if key == "V":
                        require(len(numbers) == 5 + 4 * viewers and min(numbers) >= 0,
                                "invalid viewer counters")
                        index, at, lag, encode, busy, *counters = numbers
                        offset = 4 * viewer
                        size, packets, drops, delay = counters[offset:offset + 4]
                        numbers = (index, at, lag, size, encode, drops, delay, busy,
                                   packets, sum(counters[::4]))
                    else:
                        # Native and pinned single-viewer comparison binaries.
                        require(viewers == 1 and len(numbers) == 8 and min(numbers) >= 0,
                                "invalid source sample")
                        numbers.extend((None, numbers[3]))
                else:
                    require(len(numbers) in (4, 5, 6) and min(numbers[:4]) >= 0
                            and all(v >= -1 for v in numbers[4:5]) and all(v >= 0 for v in numbers[5:]),
                            "invalid received sample")
                require(numbers[0] > previous, "nonmonotonic or duplicate frame")
                previous = numbers[0]
                yield numbers
            elif key == "S":
                require(len(numbers) == 3, "invalid resource summary")
                summary[tag] = numbers
            elif key == "K":
                events = summary.setdefault("K", [])
                require(tag == "R" and "L" not in summary and len(events) < 2
                        and len(numbers) == 3 and 0 <= numbers[0] < numbers[1] == previous
                        and numbers[2] > 0, "invalid rotation record")
                events.append(numbers)
            elif key == "L":
                require(tag == "R" and key not in summary and len(numbers) == 4 and min(numbers) >= 0,
                        "invalid receiver counters")
                summary[key] = numbers
            else:
                raise ValueError("unexpected trace record")
    require(tag in summary and (tag == "T" or "L" in summary), "missing endpoint summary")


def percentile(hist, p):
    target = (sum(hist.values()) * p + 99) // 100
    for bucket, freq in sorted(hist.items()):
        target -= freq
        if target <= 0:
            return bucket
    raise ValueError("no measurements")


def summarize(folder, options, *, viewer=0, source=None):
    # Merge ordered logs in bounded memory, even for a 72-hour run.
    fps = 30 if options.mode == "preview" else 60
    live = options.mode in WIRE_LIMIT
    audio, audio_lag = Counter(), Counter()
    missing_audio = 0
    summary = {}
    received = rows(folder / "rx.trace", "R", summary)
    current = next(received, None)
    sent = matched = late = repaired = total = dropped = jitter = 0
    publisher_bytes = 0
    media_packets = None
    wrap = 120 + options.frames // 2
    wrap_audio = 0
    sdk, scheduled, enc, dec, start_lag, between = (Counter() for _ in range(6))
    busy_lag, wake_lag = Counter(), Counter()
    first = last = schedule_start = last_video = last_output = None
    max_bucket = 1_000_000  # Saturate at one second to bound histogram memory.
    sent_rows = rows((source or folder) / "tx.trace", "T", summary, options.viewers, viewer)
    for index, at, lag, size, encode, drops, delay, busy, packets, all_bytes in sent_rows:
        require(index == sent, "incomplete send trace")
        sent += 1
        result = None
        if current is not None and current[0] == index:
            result = current
            current = next(received, None)
        if index < 120:
            continue
        if first is None:
            first = at
            schedule_start = at - lag
        require(last is None or at >= last, "sender clock moved backwards")
        last = at
        total += size
        publisher_bytes += all_bytes
        if packets is not None:
            media_packets = (media_packets or 0) + packets
        dropped += drops
        jitter = max(jitter, delay)
        enc[min(max_bucket, (encode + 999) // 1000)] += 1
        start_lag[min(max_bucket, (lag + 999) // 1000)] += 1
        require(0 <= busy <= lag, "inconsistent capture timing")
        busy_lag[min(max_bucket, (busy + 999) // 1000)] += 1
        wake_lag[min(max_bucket, (lag - busy + 999) // 1000)] += 1
        if result is not None:
            _, end, decode, repairs, *timing = result
            require(last_video is None or end >= last_video, "receiver clock moved backwards")
            last_video = end
            audio_wait = 0
            if live:
                require(len(timing) in (1, 2), "missing audio trace")
                if len(timing) == 2:
                    audio_wait = timing[1]
                    require(timing[0] < 0 or audio_wait == 0 or audio_wait == timing[0], "invalid late audio trace")
                if timing[0] < 0:
                    missing_audio += 1
                else:
                    audio[min(max_bucket, timing[0])] += 1
                    audio_lag[min(max_bucket, audio_wait)] += 1
                    if options.rollover and abs(index - wrap) <= 1 and audio_wait == 0:
                        wrap_audio += 1
            last_output = max(last_output or 0, end + audio_wait * 1000)
            elapsed = end - at
            require(elapsed >= -options.skew_us * 1000, "invalid clock alignment")
            # Use the conservative end of the supplied clock-error interval.
            elapsed += options.skew_us * 1000
            sdk[min(max_bucket, (elapsed + 999) // 1000)] += 1
            playout = elapsed + lag + audio_wait * 1000
            scheduled[min(max_bucket, (playout + 999) // 1000)] += 1
            dec[min(max_bucket, (decode + 999) // 1000)] += 1
            # Native and Studio strip encoding/decoding can overlap packet I/O.
            # Only external whole-picture access units have serial codec stages.
            if options.mode in ("avc", "hevc", "preview"):
                between[min(max_bucket, max(0, elapsed - encode - decode + 999) // 1000)] += 1
            repaired += repairs
            matched += 1
            late += int(playout * fps > 1_000_000_000)
    require(current is None and sent == options.frames + 120, "inconsistent endpoint traces")
    require(options.rollover or "K" not in summary, "unexpected rotation record")
    require(last > first, "invalid trial duration")
    link, pacing = budget(options)
    metrics = dict(revision=getattr(options, "revision", os.environ["GITHUB_SHA"]), mode=options.mode,
                   profile=options.profile, streams=options.streams, viewers=options.viewers,
                   scene=options.scene, frame_path=options.frame_path, studio_interleaving=options.studio_interleaving,
                   rollover=options.rollover, connected_udp=options.connected_udp,
                   fragment_bytes=options.fragment_bytes, link_mbps=link, pacing_mbps=pacing, loss=options.loss,
                   impairment=getattr(options,"impairment",None), affected_packets=getattr(options,"affected",0),
                   path="loopback" if options.role == "both" else "lan",
                   clock_error_us=options.skew_us, stream=folder.name,
                   frames=options.frames, received=matched, missed=late + options.frames - matched,
                   media_mbps=total * 8 * fps / options.frames / 1e6,
                   media_packets=media_packets,
                   publisher_mbps=publisher_bytes * 8 * fps / options.frames / 1e6,
                   injected_drops=dropped, max_jitter_us=jitter,
                   binary_bytes=options.binary.stat().st_size,
                   timer="spin" if "PRISM_SPIN_TIMING" in os.environ else
                         "coarse" if "PRISM_COARSE_TIMING" in os.environ else "absolute")
    if not matched:
        metrics.update(sdk_us=None, delivered_fps=0, failed_gates=["no deliveries"])
        print(json.dumps(metrics, sort_keys=True), flush=True)
        return metrics["failed_gates"] if options.gate or not (options.loss or metrics["impairment"]) else []
    for role in ("T", "R"):
        used, start_rss, end_rss = summary[role]
        require(used > 0 and end_rss >= start_rss > 0, "resource sample unavailable")
    cpu, initial, peak = [sum(v) for v in zip(summary["T"], summary["R"], strict=True)]
    expired, evicted, hits, rekeys = summary["L"]
    duration = (last - first) / 1e9 + 1/fps
    # A burst catching up after warmup cannot deliver faster than capture.
    # Include backlog that remains at the last decoded frame in throughput.
    delivery = max(options.frames / fps, duration,
                   (last_output + options.skew_us * 1000 - schedule_start) / 1e9)
    metrics.update(audio_ready_p99_us=percentile(audio,99) if audio else None,
                   missing_audio=missing_audio,
                   audio_late_frames=sum(audio_lag.values()) - audio_lag[0],
                   audio_late_p99_us=percentile(audio_lag, 99) if audio_lag else None,
                   delivered_fps=matched/delivery, expired=expired, evicted=evicted,
                   repaired_strips=repaired, recycled=hits, rekeys=rekeys,
                   cpu_cores=cpu/1e6/duration, peak_rss_mib=peak/2**20,
                   tx_cpu_cores=summary["T"][0]/1e6/duration,
                   rx_cpu_cores=summary["R"][0]/1e6/duration,
                   tx_peak_mib=summary["T"][2]/2**20,
                   rx_peak_mib=summary["R"][2]/2**20,
                   peak_growth=peak/initial-1 if initial else None,
                   sdk_us=[percentile(sdk, p) for p in (50, 95, 99)],
                   scheduled_p99_us=percentile(scheduled, 99),
                   start_lag_us=[percentile(start_lag, p) for p in (50, 95, 99)],
                   busy_lag_us=[percentile(busy_lag, p) for p in (50, 95, 99)],
                   wake_lag_us=[percentile(wake_lag, p) for p in (50, 95, 99)],
                   between_codecs_us=[percentile(between, p) for p in (50, 95, 99)] if between else None,
                   encode_p50_us=percentile(enc, 50), decode_p50_us=percentile(dec, 50),
                   encode_p95_us=percentile(enc, 95), decode_p95_us=percentile(dec, 95))
    checks = {
        "throughput": matched == options.frames and matched/delivery >= fps*0.999,
        "deadlines": metrics["missed"] * 1000 < options.frames,
        "sdk_latency": all(x <= y for x, y in zip(metrics["sdk_us"], (8000,12000,16667))),
        "bandwidth": not live or 0 < metrics["media_mbps"] <= WIRE_LIMIT[options.mode],
        "link": link is None or 0 < metrics["media_mbps"] <= pacing,
        "audio": not live or (bool(audio) and missing_audio == 0 and metrics["audio_ready_p99_us"] <= 20000),
        "memory": initial > 0 and peak <= 80*2**20 and peak <= 1.05*initial,
        "cpu": 0 < metrics["cpu_cores"] <= 1.5,
        "rotation": options.frames <= 24*3600*fps or rekeys > 0,
    }
    if options.rollover:
        events = summary.get("K", [])
        metrics.update(rotation_us=[e[2] for e in events], rotation_frames=[e[:2] for e in events],
                       wrap_audio_frames=wrap_audio)
        checks["rollover"] = (
            rekeys == len(events) == 2 and wrap_audio == 3
            and 120 + options.frames // 4 <= events[0][0] < events[0][1] < wrap
            and 120 + 3 * options.frames // 4 <= events[1][0] < events[1][1] < sent
            and all(e[2] < 80_000 for e in events)
        )
    metrics["failed_gates"] = [key for key, passed in checks.items() if not passed]
    print(json.dumps(metrics, sort_keys=True), flush=True)
    if options.gate:
        return metrics["failed_gates"]
    return ["rollover"] if not checks.get("rollover", True) else []


def wait(path, timeout=600):
    deadline = time.monotonic() + timeout
    while not path.exists():
        require(time.monotonic() < deadline, "other lab endpoint did not finish")
        time.sleep(1)


class Impairment:
    """Single-pair loopback experiment. Forward opaque datagrams without logging them."""

    def __init__(self, kind):
        self.kind = kind
        self.count = self.affected = 0
        self.pending = []
        self.client = self.server = None
        self.sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        self.sock.bind(("127.0.0.1", 0))
        self.sock.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 4 * 1024**2)
        self.sock.setblocking(False)

    def delay(self, packet):
        if len(packet) < 24 or packet[:2] != b"P2":
            return 0
        message = packet[2] >> 4
        if self.kind in ("audio-reorder", "audio-jitter"):
            if message != 8 or int.from_bytes(packet[16:18], "big") & 0x7FF:
                return 0
            self.count += 1
            if self.kind == "audio-jitter" and int.from_bytes(packet[8:12], "big") % 10:
                return 0
            self.affected += 1
            return .001 if self.kind == "audio-reorder" else .022
        if message not in (1, 2, 3):
            return 0
        self.count += 1
        if self.kind == "burst" and (self.count - 1) % 500 < 5:
            self.affected += 1
            return -1
        if self.kind == "reorder" and self.count % 20 == 0:
            self.affected += 1
            return 0.001
        if self.kind == "jitter":
            self.affected += 1
            return ((self.count // 32) % 9) * 0.00025
        return 0

    def step(self, folder):
        if self.server is None:
            path = folder / "ready"
            if not path.exists():
                time.sleep(.001)
                return
            ip, port = path.read_text().split(":")
            require(ip == "127.0.0.1", "loopback required")
            self.server = (ip, int(port))
        now = time.monotonic()
        while self.pending and self.pending[0][0] <= now:
            _, _, packet, dest = heapq.heappop(self.pending)
            self.sock.sendto(packet, dest)
        timeout = max(0, self.pending[0][0] - now) if self.pending else .005
        if not select.select([self.sock], [], [], timeout)[0]:
            return
        packet, peer = self.sock.recvfrom(65535)
        if self.client is None and peer != self.server:
            self.client = peer
        if peer not in (self.client, self.server):
            return
        dest = self.client if peer == self.server else self.server
        delay = self.delay(packet)
        if delay > 0:
            require(len(self.pending) < 4096, "relay saturated")
            heapq.heappush(self.pending, (time.monotonic() + delay, self.count, packet, dest))
        elif delay == 0:
            self.sock.sendto(packet, dest)


def run(args, base, temp):
    roles = ("rx", "tx") if args.role == "both" else (args.role,)
    children = []
    env = os.environ.copy()
    env.pop("PRISM_TEST_RELAY", None)
    env.pop("PRISM_AUDIO_WAIT_MS", None)
    if args.impairment in ("audio-reorder", "audio-jitter"):
        env["PRISM_AUDIO_WAIT_MS"] = "3"
    env["PRISM_PACING_MBPS"] = str(budget(args)[1])
    env["PRISM_SCENE"] = args.scene
    env["PRISM_FRAME_PATH"] = args.frame_path
    env["PRISM_FRAGMENT_BYTES"] = str(args.fragment_bytes)
    env["PRISM_INTERLEAVE"] = "1" if args.studio_interleaving else "0"
    env["PRISM_CONNECTED_UDP"] = "1" if args.connected_udp else "0"
    env["PRISM_ROLLOVER"] = "1" if args.rollover else "0"
    relay = Impairment(args.impairment) if args.impairment else None
    if relay:
        env["PRISM_TEST_RELAY"] = str(relay.sock.getsockname()[1])
    try:
        paths=args.streams*args.viewers
        for i in range(paths):
            (base / str(i)).mkdir(parents=True, exist_ok=True)
        for i in range(paths):
            folder = base / str(i)
            for role in roles:
                if role == "tx" and args.viewers > 1 and i:
                    continue
                path = temp / f"{i}-{role}"
                with path.open("wb") as output:
                    cmd = [args.binary, role, args.mode, folder,
                           f"{args.ip}:{5290+i if args.role != 'both' else 0}",
                           str(args.frames + 120), str(args.loss), str(paths)]
                    if args.mode in WIRE_LIMIT:
                        cmd.append(str(args.viewers))
                    children.append((subprocess.Popen(cmd, stdout=output, env=env), path, folder, role))
        deadline = time.monotonic() + 600 + args.frames / (15 if args.mode=="preview" else 30)
        while any(child.poll() is None for child, *_ in children):
            require(time.monotonic() < deadline, "experiment timeout")
            require(all(c.poll() in (None,0) for c,*_ in children), "endpoint failed")
            if relay:
                relay.step(base / "0")
            else:
                time.sleep(.2)
        if relay:
            require(relay.affected > 0, "impairment not exercised")
            args.affected = relay.affected
        for child, path, folder, role in children:
            require(child.returncode == 0, "endpoint failed")
            shutil.copyfile(path, folder / (role + ".pending"))
            (folder / (role + ".pending")).rename(folder / (role + ".trace"))
        if "rx" in roles:
            failures = []
            for i in range(paths):
                folder = base / str(i)
                source = base / "0" if args.viewers > 1 else folder
                wait(source / "tx.trace")
                failures.extend(summarize(folder, args, viewer=i % args.viewers, source=source))
            require(not failures, f"failed gates {failures}")
    finally:
        if relay:
            relay.sock.close()
        for child, *_ in children:
            if child.poll() is None:
                child.kill()
            child.wait()


if __name__ == "__main__":
    parser=argparse.ArgumentParser()
    parser.add_argument("binary",type=Path)
    parser.add_argument("mode",choices=(*WIRE_LIMIT,"i422","nv12"))
    parser.add_argument("--profile", default="release")
    parser.add_argument("--built-from", type=Path, help="checkout used to build a paired loopback endpoint")
    parser.add_argument("--fragment-bytes", type=int, choices=FRAGMENT_WIDTHS,
                        default=os.environ.get("PRISM_FRAGMENT_BYTES", "1390"))
    parser.add_argument("--link", choices=LINKS, default=os.environ.get("PRISM_LINK_MBPS", "default"))
    parser.add_argument("--frame-path", choices=("packed", "surface"),
                        default=os.environ.get("PRISM_FRAME_PATH", "packed"))
    parser.add_argument("--studio-interleaving", action="store_true")
    parser.add_argument("--rollover", action="store_true")
    parser.add_argument("--connected-udp", action="store_true")
    parser.add_argument("--scene", choices=("bars", "detail"), default=os.environ.get("PRISM_SCENE", "bars"))
    parser.add_argument("--role",choices=("rx","tx","both"),default="both")
    parser.add_argument("--frames",type=int,default=10800)
    parser.add_argument("--streams",type=int,choices=range(1,7),default=1)
    parser.add_argument("--viewers",type=int,choices=range(1,5),default=1)
    parser.add_argument("--loss",type=float,default=0)
    parser.add_argument("--impairment",choices=("burst","reorder","jitter","audio-reorder","audio-jitter"))
    parser.add_argument("--gate",action="store_true")
    args=parser.parse_args()
    require(os.environ.get("GITHUB_ACTIONS")=="true","Actions only")
    if args.built_from is not None:
        require(not args.mode.startswith("studio-high"), "paired baseline predates Studio High")
        require(args.fragment_bytes == 1390, "paired baseline requires the default fragment width")
        require(args.role == "both" and not args.gate, "paired comparison requires diagnostic loopback")
        args.revision = subprocess.check_output(
            ["git", "-C", str(args.built_from), "rev-parse", "HEAD"], text=True
        ).strip()
    validate_frame_path(args, sys.platform)
    require(not args.connected_udp or (args.role == "both" and args.built_from is None),
            "connected UDP study requires current loopback endpoints")
    require(not args.rollover or (
        args.role == "both" and args.mode in WIRE_LIMIT and args.viewers == args.streams == 1
        and not args.loss and not args.impairment and args.built_from is None
        and args.frames in (600, 10800)
    ), "rollover requires a single clean Studio or Live loopback trial")
    require(args.scene in ("bars", "detail") and args.link in LINKS, "invalid scene or link")
    require(not args.impairment or (args.role=="both" and args.viewers==args.streams==1 and not args.gate and not args.loss),
            "impairments run only in a diagnostic loopback trial")
    require(args.impairment not in ("audio-reorder","audio-jitter") or args.mode in WIRE_LIMIT,
            "audio impairment requires a negotiated audio stream")
    require(args.viewers==1 or (args.streams==1 and args.mode in WIRE_LIMIT and args.loss==0),
            "fanout requires one clean subscription source")
    require(2 <= args.frames <= 72*3600*60 and 0 <= args.loss < 1,"invalid workload")
    with tempfile.TemporaryDirectory(dir=os.environ["RUNNER_TEMP"]) as stage:
        temp=Path(stage)
        root=temp/"pair"
        args.ip="127.0.0.1"
        args.skew_us=0
        if args.role!="both":
            import ipaddress
            args.ip=ipaddress.IPv4Address(os.environ["PRISM_TX_IP" if args.mode in WIRE_LIMIT else "PRISM_RX_IP"])
            require(not args.ip.is_loopback and not args.ip.is_unspecified,"LAN address required")
            args.skew_us=int(os.environ["PRISM_CLOCK_ERROR_US"])
            require(0 < args.skew_us <= 500,"lab clock error bound required")
            share=Path(os.environ["PRISM_LAB_ROOT"])
            require(share.is_absolute() and share.is_dir(),"isolated lab share required")
            root=share/("run-"+os.environ["GITHUB_RUN_ID"]+"-"+os.environ["GITHUB_RUN_ATTEMPT"])
            root.mkdir(exist_ok=True)
            identity=json.dumps([os.environ["GITHUB_SHA"],args.mode,args.frames,args.streams,args.viewers,
                                 args.profile,str(args.ip),args.skew_us,args.loss,args.scene,budget(args),args.frame_path,args.studio_interleaving,args.fragment_bytes])
            pending=root/(args.role+".tmp")
            pending.write_text(identity)
            pending.rename(root/(args.role+".json"))
            peer=root/("rx.json" if args.role=="tx" else "tx.json")
            wait(peer)
            require(peer.read_text()==identity,"endpoints disagree on revision or workload")
        try:
            run(args,root,temp)
        finally:
            if args.role=="rx" and root.exists():
                shutil.rmtree(root)
