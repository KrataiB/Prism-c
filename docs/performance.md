# Performance measurements

These are historical measurements of specific builds and setups. Host loopback
results are useful for comparing code changes on the same machine. See
[interop compatibility](interop-compatibility.md) for network and hardware evidence.
For a quick local check, use the [README example](../README.md#try-it-on-one-machine).
Run benchmark verification on the GitHub Actions runner. The commands below
document the setups used to collect the historical results.

## Streaming rewrite comparison

The compatibility reference is `fef5c4d`. The timing patch adds `selftest`
percentiles and strip 0 timing to the reference. The candidate includes the
media and transport changes. Both builds use Rust 1.100.1 in release mode.
Both use the same 1080p source, IPv4 loopback, 1,390-byte fragment width,
and interleaved G8 burst FEC.

### Build the reference and candidate

Build the reference in a detached worktree. Run these commands from the
candidate repository root.

```sh
mkdir -p visual-test-out
run_dir=$(mktemp -d "$PWD/visual-test-out/t4-baseline.XXXXXX")
patch="$PWD/benchmarks/prism-bench/selftest-fef5c4d.patch"
git worktree add --detach "$run_dir/reference" fef5c4d
git -C "$run_dir/reference" apply "$patch"
cargo build --manifest-path "$run_dir/reference/Cargo.toml" --release --locked -p prism-cli
```

Build the candidate. Run the component benchmark and the two loopback cases.

```sh
cargo build --release --locked -p prism-cli -p prism-bench
target/release/prism-bench
target/release/prism selftest --codec t4 --pix-format nv12 --frames 1080 --json
target/release/prism selftest --codec t4 --pix-format yuv422p --frames 1080 --json
```

Repeat both loopback cases with `"$run_dir/reference/target/release/prism"`.
Alternate which build runs first in each pair.

### Read the metrics

`selftest` measures time from send start to two events:

- The receiver completes reassembly of strip 0.
- The receiver returns the complete decoded frame.

It reports p50, p95, and p99 for each event. Strip 0 statistics include
complete pictures with a matching timestamp. A missing frame or a frame that
completes after one frame interval counts as a deadline miss. `delivered_fps`
uses elapsed stream time. Both timestamps use the same host clock.

Use `/usr/bin/time -l` for CPU and peak resident set size (RSS) on macOS.
On Linux, use `perf stat` and `/usr/bin/time -v`. The macOS host had Command
Line Tools, so the allocation measurements used `malloc_history`.

### Paired macOS results

Each layout used three pairs of 1,080 pictures from the same moving-bar source.
The host was an Apple M6 with macOS 27.3. Every run delivered all pictures at
about 60 fps with exact pixels and presentation timestamps (PTS). This
candidate precedes the session timer check during receive drains.

| Layout | Build | Complete-frame p50 (ms) | p95 (ms) | p99 (ms) | Deadline misses |
| --- | --- | --- | --- | --- | --- |
| NV12 | Reference | 4.28 / 4.31 / 4.29 | 5.11 / 5.16 / 5.35 | 5.80 / 6.25 / 7.48 | 0 / 0 / 2 |
| NV12 | Candidate | 3.41 / 3.45 / 3.43 | 4.14 / 4.06 / 4.30 | 4.78 / 4.71 / 5.63 | 0 / 0 / 0 |
| Planar 4:2:2 | Reference | 4.78 / 5.05 / 4.72 | 6.11 / 8.14 / 6.10 | 7.46 / 12.63 / 6.88 | 0 / 7 / 0 |
| Planar 4:2:2 | Candidate | 4.03 / 3.89 / 4.20 | 5.28 / 4.74 / 6.68 | 6.53 / 5.90 / 10.19 | 0 / 0 / 4 |

NV12 complete-frame p95 and p99 decreased in all three pairs. The planar
median decreased in each pair. In the third planar pair, p95, p99, and deadline
misses increased. The following ranges cover the same runs.

| Layout | Build | Strip 0 p95 (ms) | Peak RSS (MiB) | CPU time per 18-second stream (s) |
| --- | --- | --- | --- | --- |
| NV12 | Reference | 0.146–0.152 | 45.50–52.45 | 8.83–8.97 |
| NV12 | Candidate | 0.146–0.155 | 45.25–51.36 | 8.79–8.96 |
| Planar 4:2:2 | Reference | 0.173–0.322 | 55.25–60.13 | 9.88–10.37 |
| Planar 4:2:2 | Candidate | 0.175–0.305 | 48.02–52.05 | 9.84–10.69 |

The SDK removed one copy of the coded data. This saved 920,444,310 bytes per
NV12 run and 1,009,179,936 bytes per planar run.

One additional pair per layout included the session timer check. All four
runs delivered 1,080 exact pictures. The arrows show reference to candidate.
CPU time is the sum of user and system time.

| Layout | Complete p50 (ms) | Complete p95 (ms) | Complete p99 (ms) | Strip 0 p95 (ms) | Deadline misses | CPU (s) | Peak RSS (MiB) |
| --- | --- | --- | --- | --- | --- | --- | --- |
| NV12 | 4.37 → 3.61 | 7.95 → 4.66 | 16.64 → 5.84 | 0.401 → 0.176 | 10 → 0 | 9.19 → 9.03 | 49.52 → 53.31 |
| Planar 4:2:2 | 4.81 → 4.03 | 6.84 → 5.39 | 13.03 → 8.39 | 0.198 → 0.193 | 7 → 1 | 10.21 → 10.17 | 52.14 → 56.03 |

Peak RSS increased for both layouts in the additional pair. The Linux VM
and Miri ran during parts of the macOS measurements. Their activity contributed
to local CPU and memory contention.

### Sustained loopback

The same macOS host ran one 10,800-picture stream per layout at 1080p60.
Each run took 180 seconds. Both runs had zero pixel errors, PTS errors, and
expired strips. To repeat the runs, use `--frames 10800` in both loopback commands.

| Layout | Delivered | Complete p50 (ms) | Complete p95 (ms) | Complete p99 (ms) | Deadline misses | CPU (s) | Peak RSS (MiB) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| NV12 | 10,800/10,800 | 3.48 | 4.65 | 6.17 | 11 | 90.62 | 53.22 |
| Planar 4:2:2 | 10,800/10,800 | 3.92 | 5.30 | 7.81 | 15 | 99.98 | 59.19 |

A later fix changed the order of receive timer checks and the Linux socket
ABI initialization. Each layout then passed a 240-picture macOS smoke test
with exact pixels and PTS. Both smoke tests had zero deadline misses. The
sustained results use the earlier build.

### Component benchmarks

The benchmark warms up the codecs before it measures T4 encode and decode.
It uses seeded high-entropy input for 16-row strips and the tallest strip in
each layout. It also measures P2.1 packetization and reassembly with
out-of-order data and a repaired one-byte tail.

`working_buffer_bytes` counts the explicit input, output, stored packet, and
parity buffers in each new case. Codec scratch, receiver slots, and other
allocations contribute to process RSS.

| Case | p50 (µs) | p95 (µs) | p99 (µs) |
| --- | ---: | ---: | ---: |
| T4 planar encode, 149 rows | 486 | 708 | 1,123 |
| T4 planar decode, 149 rows | 45 | 46 | 48 |
| T4 NV12 encode, 144 rows | 353 | 437 | 513 |
| T4 NV12 decode, 144 rows | 36 | 57 | 78 |
| P2.1 packetization, 97,301 bytes | 25 | 58 | 90 |
| P2.1 reassembly, 97,301 bytes | 24 | 45 | 65 |

This table shows one release run.

### Receive and scheduling experiments

Three macOS pairs used 360 planar pictures each. Both builds transferred
ownership of each coded strip. The builds differed in when they decoded each
strip. All six runs delivered exact pixels and PTS.

| Decode timing | Complete-frame p95 (ms) |
| --- | --- |
| Deferred | 6.47 / 7.41 / 6.33 |
| Immediate | 6.31 / 6.12 / 6.19 |

The NV12 tail results varied. Immediate decode releases coded storage after
each strip and preserves the four-picture window.

Three Linux arm64 VM pairs used 360 planar pictures each. One build received
one datagram at a time and deferred decode. The other received batches and
decoded immediately. All runs delivered exact pictures.

| Configuration | Complete-frame p95 (ms) | Context switches from `perf stat` |
| --- | --- | --- |
| Single receive, deferred decode | 11.22 / 5.65 / 8.42 | 153,997 / 126,489 / 142,351 |
| Batched receive, immediate decode | 5.48 / 7.21 / 5.59 | 99,918 / 129,496 / 117,265 |

The comparison measures both changes together. A separate test used `strace -f -c`.
The batched receiver handled 91,801 datagrams in 78,672 `recvmmsg` calls.
Tracing affected pacing. Single receives delivered 43 of 120 complete pictures.
Batches delivered 120 of 120. These results describe syscall behavior under
tracing overhead.

The JPEG XS ordering test lets strip 2 finish before strip 1. The sender emits
strips in order `0, 2, 1` and sets the final flag on strip 1. Separate macOS
loopback runs used parallel strips at 1080p60. Each run used 12 warmup pictures
and 120 timed pictures. All six runs delivered every picture and preserved PTS.

| Build | Complete-frame p95 (ms) | Complete-frame p99 (ms) | Deadline misses |
| --- | --- | --- | --- |
| Reference | 11.51 / 11.07 / 11.40 | 12.03 / 11.69 / 11.87 | 0 / 0 / 0 |
| Candidate | 11.35 / 10.94 / 10.39 | 21.84 / 11.77 / 10.94 | 2 / 0 / 0 |

The ordering test shows that the sender can emit a ready strip ahead of a
slower strip. The paired latency results vary with this source.

### Allocation and fault tests

With `MallocStackLogging=full`, the test counted `ALLOC` records from process
start to the live `malloc_history -allEvents` sample at five seconds. NV12
counts were 3,826 for the reference and 3,519 for the candidate. Planar counts
were 3,810 and 3,668. All four processes delivered 420 exact pictures. The
counts include startup, source generation, and validation. Profiling adds
measurement overhead.

The owned buffer transfer removes one SDK copy per completed coded strip.
With no packet loss, `coded_bytes_sent` gives the total size of these copies.
`strips_completed` and `datagrams_received` give receiver totals. The receiver
still copies payloads during packet assembly and decoded frames under `HoldPrevious`.

The deterministic repair tests cover a lost final byte and out-of-order
datagrams. With a configured drop rate of 0.0005, one NV12 run completed 239
of 240 pictures. It repaired 69 strips and counted the missing picture as a
deadline miss.

FFmpeg `testsrc2` supplied 120 pictures per layout at 60 fps. Both runs received
exact pixels and PTS. In separate 240-picture tests, both layouts delivered all
pictures at 75 and 90 fps. The planar 75 fps test had one deadline miss. These
results cover short local runs.

Run these commands from the repository root to repeat the `testsrc2` test.

```sh
mkdir -p visual-test-out
run_dir=$(mktemp -d "$PWD/visual-test-out/t4-source.XXXXXX")
ffmpeg -nostdin -v error -f lavfi -i testsrc2=size=1920x1080:rate=60 \
  -frames:v 120 -c:v ffv1 "$run_dir/testsrc2.mkv"
for layout in nv12 yuv422p; do
  target/release/prism pack --input "$run_dir/testsrc2.mkv" \
    --output "$run_dir/testsrc2-$layout.pxv" --pix-format "$layout" --fps 60
  target/release/prism selftest --codec t4 --pix-format "$layout" \
    --input "$run_dir/testsrc2-$layout.pxv" --json
done
```

For hardware results and open physical tests, see [interop compatibility](interop-compatibility.md).

## Earlier codec measurements

These results are from macOS arm64 on 2026-12-20 with Rust 1.100.1 in release
mode. Three consecutive `cargo run --release -p prism-bench` processes used
10 warmup samples and 101 measured samples each. Each codec sample encodes and
decodes one 1920×16 planar 4:2:2 strip and checks the bytes. Each P1 sample
packetizes 100 strips with parity.

| Operation | Median ns (three runs) | p95 ns (three runs) | Aggregate MiB/s range |
| --- | --- | --- | --- |
| L1 | 35875 / 13417 / 13458 | 73583 / 13500 / 19000 | 1177-4364 |
| L2 | 121792 / 44208 / 45000 | 182333 / 44334 / 65542 | 445-1341 |
| L3 | 95042 / 41250 / 38958 | 106375 / 43084 / 60167 | 672-1444 |
| T3 | 65166 / 38875 / 37250 | 103333 / 39125 / 50667 | 790-1506 |
| T4 | 61000 / 39750 / 37917 | 101875 / 63667 / 56375 | 830-1427 |
| P1, 100 strips | 209667 / 138375 / 139792 | 292583 / 185958 / 166000 | 27113-40364 |

Cold caches and code paging slowed the first process in every row. The last
two agree within a few percent. Codec working buffers total 703,983 bytes.
P1 input and packet buffers total 62,842 bytes. Peak process RSS ranged from
1,966,080 to 2,146,304 bytes. This measure covers the entire process.

The earlier Zig 0.17.1 implementation used `-Doptimize=ReleaseSafe` on the same
machine. It recorded codec medians of about 50–200 µs and about 1.44 ms for
P1 per 100 strips. The C baseline recorded codec medians of 8,000–35,000 ns
and P1 at 143,000 ns per 100 strips.

The historical results use separate builds and different timing methods.
Use the same compiler, build mode, input, and host to check performance changes.
Use network and optical tests to measure throughput and optical latency.
The component timings vary with scheduling and clock resolution.
`cargo run --release -p prism-bench` reports newline-delimited JSON.
