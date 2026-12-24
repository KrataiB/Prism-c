"""Summarize five interleaved trials per build on a single Actions runner."""
from collections import Counter, defaultdict
import json
from statistics import median
import sys


def compare(records):
    groups = defaultdict(list)
    workloads = set()
    for row in records:
        workloads.add(tuple(row[k] for k in (
            "revision", "mode", "loss", "frames", "path", "streams", "viewers", "scene", "frame_path",
            "link_mbps", "pacing_mbps", "impairment", "timer", "clock_error_us", "stream"
        )))
        groups[row["profile"]].append(row)
    if len(workloads) != 1 or set(groups) != {"release", "performance", "compact"}:
        raise ValueError("expected one workload with all three profiles")
    for trials in groups.values():
        if len(trials) != 5 or len({r["binary_bytes"] for r in trials}) != 1:
            raise ValueError("expected five trials of one executable per profile")
    revision, mode, *_ = workloads.pop()
    print(f"### {mode} on `{revision}`")
    sample = groups["release"][0]
    print(f"{sample['scene']}, {sample['frame_path']}, {sample['path']}, {sample['pacing_mbps']} Mbps pacing per path, "
          f"{sample['streams']} streams, {sample['viewers']} viewers, {sample['timer']} timer.")
    print("Median of five trials with p99 range across trials. Negative size deltas mean smaller files.\n")
    print("| Profile | Bytes | vs release | SDK p50 / p95 / p99 (ms) | p99 range (ms) | CPU cores | Peak MiB | FPS | Misses / frames | Failed gates |")
    print("|---|---:|---:|---:|---:|---:|---:|---:|---:|---|")
    baseline = groups["release"][0]["binary_bytes"]
    for profile in ("release", "performance", "compact"):
        trials = groups[profile]
        size = trials[0]["binary_bytes"]
        ranks = list(zip(*(row["sdk_us"] for row in trials), strict=True))
        latency = " / ".join(f"{median(rank)/1000:.3f}" for rank in ranks)
        spread = f"{min(ranks[2])/1000:.3f} to {max(ranks[2])/1000:.3f}"
        cpu, peak, fps = (median(r[k] for r in trials)
                          for k in ("cpu_cores", "peak_rss_mib", "delivered_fps"))
        misses, frames = (sum(r[k] for r in trials) for k in ("missed", "frames"))
        counts = Counter(g for row in trials for g in set(row["failed_gates"]))
        failures = ", ".join(f"{k} ({v}/5)" for k, v in sorted(counts.items())) or "none"
        print(f"| {profile} | {size:,} | {size/baseline-1:+.2%} | {latency} | {spread} | "
              f"{cpu:.2f} | {peak:.2f} | {fps:.2f} | {misses} / {frames} | {failures} |")


if __name__ == "__main__":
    compare(map(json.loads, sys.stdin))
