# Performance measurements

Measured on macOS arm64 with Zig 0.17.1, `-Doptimize=ReleaseSafe`, on
2026-12-19. Three consecutive `zig build bench` processes, each with 10
warmups and 101 measured samples. Codec samples encode and decode a 1920x16
planar 4:2:2 strip (byte-exact check included); P1 samples packetize 100 such
strips, including parity.

| Operation | Median ns (three runs) | p95 ns (three runs) | Aggregate MiB/s range |
| --- | --- | --- | --- |
| L1 | 52583 / 49834 / 138750 | 54459 / 62083 / 160750 | 412-1122 |
| L2 | 100041 / 103042 / 191708 | 119625 / 137333 / 272708 | 275-566 |
| L3 | 100375 / 101959 / 165458 | 103875 / 121833 / 218625 | 338-578 |
| T3 | 100667 / 101708 / 165083 | 113834 / 130000 / 204875 | 365-570 |
| T4 | 123417 / 129458 / 199750 | 137000 / 153167 / 281750 | 294-466 |
| P1, 100 strips | 1432500 / 1442500 / 1500167 | 1558709 / 1540625 / 1642959 | 3897-4026 |

The first process is visibly slower across every row (cold caches and code
paging); the last two agree within a few percent. Codec working buffers total
703983 bytes; P1 input and packet buffers total 62842 bytes. Process peak RSS
ranged from 2326528 to 2490368 bytes as the probe progressed; it cannot
attribute memory to individual operations.

For comparison, the C baseline on the same machine recorded codec medians of
8000-35000 ns and P1 at 143000 ns per 100 strips. The Zig numbers above are not
a like-for-like regression claim: the C figures came from separate builds and
runs, and the two benchmarks differ in how the codec call is measured. The
numbers are retained so a later change can be compared against them on the same
machine and build mode.

Timings show scheduler variability and clock granularity. Report repeatable
changes with the same compiler, build mode, input and machine; do not infer
network throughput or optical latency from this in-process probe.

Run `zig build bench` (`-Doptimize=ReleaseSafe` recommended). Output is
newline-delimited JSON suitable for retaining local repeated measurements.
