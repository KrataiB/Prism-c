"""Summarize interleaved profiles or matched revisions on one Actions runner."""
from collections import Counter, defaultdict
import json
from statistics import median
import sys


WORKLOAD = (
    "mode", "loss", "frames", "path", "streams", "viewers", "scene", "frame_path", "studio_interleaving", "fragment_bytes", "rollover", "connected_udp",
    "link_mbps", "pacing_mbps", "impairment", "timer", "clock_error_us", "stream",
)


def compare(records):
    groups = defaultdict(list)
    workloads = set()
    for row in records:
        workloads.add(tuple(row[k] for k in ("revision", *WORKLOAD)))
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
          f"{sample['fragment_bytes']} B per fragment, {sample['streams']} streams, {sample['viewers']} viewers, {sample['timer']} timer.")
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


def paired(records, base, candidate):
    rows = list(records)
    order = [base, candidate, candidate, base] * 4
    if base == candidate or [r["revision"] for r in rows] != order:
        raise ValueError("expected eight pairs of two distinct revisions in alternating order")
    if len({tuple(r[k] for k in WORKLOAD) for r in rows}) != 1:
        raise ValueError("paired trials require one workload")
    if any(r["profile"] != "performance" or r["path"] != "loopback" or r["loss"]
           or r["impairment"] or not r["sdk_us"] or len(r["sdk_us"]) != 3 for r in rows):
        raise ValueError("expected clean performance loopback trials with measured latencies")
    before, after = ([r for r in rows if r["revision"] == rev] for rev in (base, candidate))
    if any(len({r["binary_bytes"] for r in group}) != 1 for group in (before, after)):
        raise ValueError("expected one executable per revision")
    sample = before[0]
    print(f"### {sample['mode']} / {sample['scene']} / {sample['frame_path']}")
    print(f"Baseline `{base}` and candidate `{candidate}`. "
          f"{sample['frames']} pictures per trial, {sample['timer']} timing, {sample['pacing_mbps']} Mbps pacing.")
    print("Eight pairs, reversing order after each pair. Changes use the median of the paired differences.")
    print("A tie counts as no reduction. Executable size is a single observation per build.\n")
    print("| Metric | Baseline | Candidate | Change | Lower in pairs |")
    print("|---|---:|---:|---:|---:|")
    sizes = [r["binary_bytes"] for r in (before[0], after[0])]
    print(f"| Binary bytes | {sizes[0]:,} | {sizes[1]:,} | {sizes[1]-sizes[0]:+,} | — |")

    def show(label, metric):
        left, right = ([metric(r) for r in group] for group in (before, after))
        changes = [b - a for a, b in zip(left, right, strict=True)]
        print(f"| {label} | {median(left):.3f} | {median(right):.3f} | "
              f"{median(changes):+.3f} | {sum(delta < 0 for delta in changes)}/8 |")

    for index, rank in enumerate([50, 95, 99]):
        show(f"SDK p{rank} ms", lambda r: r["sdk_us"][index] / 1000)
    for key in ("encode_p50_us", "decode_p50_us", "scheduled_p99_us"):
        show(key, lambda r: r[key])
    show("CPU cores", lambda r: r["cpu_cores"])
    show("Peak MiB", lambda r: r["peak_rss_mib"])
    show("Misses", lambda r: r["missed"])
    for name, group in (("Baseline", before), ("Candidate", after)):
        counts = Counter(g for row in group for g in set(row["failed_gates"]))
        failures = ", ".join(f"{k} ({v}/8)" for k, v in sorted(counts.items())) or "none"
        received = sum(row["received"] for row in group)
        outcome = f"Failed gates include {failures}." if counts else "All trials passed the measured gates."
        print(f"\n{name} delivered {received}/{sample['frames'] * 8}. {outcome}")


if __name__ == "__main__":
    trials = map(json.loads, sys.stdin)
    if len(sys.argv) == 1:
        compare(trials)
    elif len(sys.argv) == 4 and sys.argv[1] == "--paired":
        paired(trials, sys.argv[2], sys.argv[3])
    else:
        sys.exit("expected no options or --paired BASE CANDIDATE")
