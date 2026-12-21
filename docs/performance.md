# Performance measurements

Measured on macOS arm64 with Rust 1.100.1, release profile, on 2026-12-20.
Three consecutive `cargo run --release -p prism-bench` processes, each with 10
warmups and 101 measured samples. Codec samples encode and decode a 1920x16
planar 4:2:2 strip (byte-exact check included); P1 samples packetize 100 such
strips, including parity.

| Operation | Median ns (three runs) | p95 ns (three runs) | Aggregate MiB/s range |
| --- | --- | --- | --- |
| L1 | 35875 / 13417 / 13458 | 73583 / 13500 / 19000 | 1177-4364 |
| L2 | 121792 / 44208 / 45000 | 182333 / 44334 / 65542 | 445-1341 |
| L3 | 95042 / 41250 / 38958 | 106375 / 43084 / 60167 | 672-1444 |
| T3 | 65166 / 38875 / 37250 | 103333 / 39125 / 50667 | 790-1506 |
| T4 | 61000 / 39750 / 37917 | 101875 / 63667 / 56375 | 830-1427 |
| P1, 100 strips | 209667 / 138375 / 139792 | 292583 / 185958 / 166000 | 27113-40364 |

The first process is visibly slower across every row (cold caches and code
paging); the last two agree within a few percent. Codec working buffers total
703983 bytes; P1 input and packet buffers total 62842 bytes. Process peak RSS
ranged from 1966080 to 2146304 bytes as the probe progressed; it cannot
attribute memory to individual operations.

The previous implementation (Zig 0.17.1, `-Doptimize=ReleaseSafe`, same
machine) recorded codec medians of roughly 50-200 us per codec and about 1.44 ms
for P1 per 100 strips. The C baseline on the same machine recorded codec
medians of 8000-35000 ns and P1 at 143000 ns per 100 strips. These are not
like-for-like regression claims: the figures came from separate builds and
runs, and the benchmarks differ in how the codec call is measured. The numbers
are retained so a later change can be compared against them on the same machine
and build mode.

Timings show scheduler variability and clock granularity. Report repeatable
changes with the same compiler, build mode, input and machine; do not infer
network throughput or optical latency from this in-process probe.

Run `cargo run --release -p prism-bench`. Output is newline-delimited JSON
suitable for retaining local repeated measurements.
