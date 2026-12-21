# PRISM protocol readiness research record

**Status: research record; evidence pending.** This document states what primary
sources require, what the working tree was inspected to do, and what must be
measured before a production-readiness claim. It is not a conformance report, a
qualification result, or a standardization claim. Section 7 tracks every evidence
item as pending.

**Baseline and scope.** Findings are pre-fix source inspection of the
`rust-rewrite` working tree based on HEAD `319352a5`, recorded 2026-12-20, with
the uncommitted Rust rewrite preserved. Cited behavior is the inspection-time
baseline, not final current behavior; the parent implementation task will change
it. No builds, tests, or runtime captures were performed for this record, so no
acceptance criterion below is yet demonstrated.

## 1. Applicability

| Tier | Sources | Meaning for PRISM |
| --- | --- | --- |
| Directly applicable | [RFC 8085](https://www.rfc-editor.org/rfc/rfc8085.html) (UDP usage), [RFC 8899](https://www.rfc-editor.org/rfc/rfc8899.html) (DPLPMTUD; updates RFC 8085), [RFC 2119](https://www.rfc-editor.org/rfc/rfc2119.html), [RFC 8174 §2](https://www.rfc-editor.org/rfc/rfc8174.html#section-2), [RFC 8126 §§2.2–2.3](https://www.rfc-editor.org/rfc/rfc8126.html#section-2.2) | Requirements on any UDP application, on path-MTU discovery, and on normative vocabulary and registries. PRISM's own requirements should be written in this vocabulary with stable identifiers. |
| Design reference only | RTP/RTCP: [RFC 3550 §6.4.1](https://www.rfc-editor.org/rfc/rfc3550.html#section-6.4.1), [RFC 4585 §§3.2, 6.2.1, 6.3.1.1](https://www.rfc-editor.org/rfc/rfc4585.html#section-3.2). QUIC: [RFC 9000](https://www.rfc-editor.org/rfc/rfc9000.html), [RFC 9002 §7](https://www.rfc-editor.org/rfc/rfc9002.html#section-7), [RFC 9221 §§3, 5](https://www.rfc-editor.org/rfc/rfc9221.html#section-3) | Useful semantics for feedback, pacing, and a future transport mapping. Their keywords bind only implementations that adopt those protocols; PRISM does not, so nothing here is an RTP or QUIC conformance requirement. |
| Layering and maturity reference | [RFC 9110 §§1.1–1.3](https://www.rfc-editor.org/rfc/rfc9110.html#section-1.1), [RFC 9293 §2.2](https://www.rfc-editor.org/rfc/rfc9293.html#section-2.2), [RFC 2026 §1.2](https://www.rfc-editor.org/rfc/rfc2026.html#section-1.2), [RFC 6410 §§2–2.2](https://www.rfc-editor.org/rfc/rfc6410.html#section-2) | How to separate application semantics, wire/state-machine contract, transport behavior, and deployment applicability; what independent-implementation evidence maturity would require. |

RFC citations identify the guidance relied on; they do not imply PRISM conforms
to those documents.

## 2. Baseline findings (pre-fix source inspection)

| ID | Finding | Source basis | Inspection evidence |
| --- | --- | --- | --- |
| B1 | Negotiated pacing is disconnected from emission. Default 1080p60 sets `pacing_mbps: None`; the sender builds its pacer from local config while negotiation clamps opening/steady rates. | RFC 8085 §3.1, §3.1.2, §3.1.5–§3.1.6 | `crates/prism-sdk/src/config.rs:315`, `sender.rs:193–195`, `crates/prism-session/src/negotiation.rs:326`; specification §9.3 (`prism-specification.md:610`) |
| B2 | IPv4 DF / IPv6 fragmentation-prevention MUST is absent; send errors collapse to `Status::Io`, losing message-too-large detail. | RFC 8085 §3.2 | `crates/prism-platform/src/udp.rs:103–128`, `:141–150`; specification §7.5 (`prism-specification.md:399`) |
| B3 | DPLPMTUD SHOULD is absent. `MTU_PROBE` has framing and dispatch but answers with an uncorrelated empty KEEPALIVE; no probe identity, search bounds, retry timer, or discovered width exists. | RFC 8899 §§4.1–4.3, 5.2, 6.1 | `crates/prism-session/src/control.rs:172–260`, `:232`; `session.rs` has no discovery state; `negotiation.rs:326` |
| B4 | Published byte offsets contradict the implementation: strip/fragment occupy bytes 16–17 and MTU 18–19, while §7.2 lists overlapping ranges. | RFC 2119 (normative clarity) | `crates/prism-media/src/media/wire.rs:232` vs `prism-specification.md:354`; a local ignored conformance document already records the erratum |
| B5 | Built-in feedback is incomplete: jitter is initialized to zero and never updated, loss EWMA samples only completed strips, and expiry has separate counters. | RFC 3550 §6.4.1 (design reference) | `crates/prism-media/src/media/receiver.rs:349`, `:692`, `:769`; `crates/prism-sdk/src/receiver.rs:707`; sender consumes loss but not `fec_hint`/`rx_jitter_us` (`sender.rs:584`) |
| B6 | `recv_frame(0)` checks an already-expiring deadline before attempting receive, so zero-timeout polling does not reliably drain queued UDP data; the native viewer depends on it. The hub also blocks in `frames.recv()` while idle, so keepalives, feedback, close, and timers are not serviced. | RFC 8085 §3.1 (timely feedback) | `crates/prism-sdk/src/receiver.rs:529`, `:340`; `apps/prism-web/src/ui.rs:113`; `apps/prism-web/src/main.rs:473` |
| B7 | Registry and lifecycle text lag the implementation: burst XOR FEC is the SDK default while §13.1 reserves its message ID; §8.6 promises fourteen retransmission attempts while §8.10 and the SDK default are eight and five seconds; CLI sender `auto` can offer H.264/T4 while receiver `auto` selects HEVC. | RFC 8085 §3.1.1 (timer clarity), RFC 8126 §§2.2–2.3 | `config.rs:306`, `:319`; `apps/prism-cli/src/main.rs:114`, `:180`; specification §8.6, §8.10, §13.1 |
| B8 | Verification is configured broadly but not evidenced in this record: cross-platform CI, fuzz harnesses, Miri, and interop jobs are declared; JPEG XS is outside the CI feature matrix; docs label platforms "CI-run" without recorded run URLs. | RFC 2026 §1.2, RFC 6410 §2.2 | `.github/workflows/ci.yml:20`, `:74`, `:94`, `:111`, `:129`; `crates/prism-sdk/Cargo.toml:12`; `docs/api-contracts.md:93` |

## 2a. Implementation progress (2026-12-20, macOS arm64)

Changes made against the baseline above, with their proof:

- **Pacing cap (B1, partial).** When a local pacing limit is configured, the
  sender now uses the lower of it and the negotiated steady rate
  (`crates/prism-sdk/src/sender.rs`, `negotiated_rate_mbps`). Unit test
  `negotiated_rate_is_capped_by_both_limits`. The default still has no pacer,
  opening-to-steady transition is not implemented, and aggregate accounting
  across control/feedback traffic is still open.
- **Zero-timeout polling (B6, partial).** `recv_frame(0)` now drains queued
  datagrams without blocking before finishing the pending frame, and
  `next_raw_strip(0)` performs one non-blocking poll
  (`crates/prism-sdk/src/receiver.rs`). Integration test
  `zero_timeout_recv_frame_still_polls_queued_datagrams`. The web hub's
  viewer loop now services `poll_feedback` while no camera frame arrives
  (`apps/prism-web/src/main.rs`); that application path has no automated test.
- **Wire table (B4, fixed for the published specification).**
  §7.2 now states bytes 16–17 = BE16 `(strip_id << 11) | frag_idx`,
  18–19 = `mtu_width`, 20–23 = `strip_size`; §7.5 treats RFC 9000's 1200
  bytes as a UDP payload and corrects the IPv6 fragmentation wording. Test
  `header_matches_literal_byte_vector` pins the DATA header to literal bytes
  `50 32 19 3A 01 23 45 67 89 AB CD EF 10 20 30 40 AB 45 12 34 00 3B 84 05`.
- **Feedback (B5, partial).** The receiver now maintains an RTP-style
  per-frame transit jitter EWMA against `pts_90khz`, and incomplete-strip
  expiry feeds the loss EWMA (`crates/prism-media/src/media/receiver.rs`).
  Unit tests `feedback_jitter_tracks_transit_deviation` and
  `expired_incomplete_strips_feed_the_loss_estimate`. The sender still does
  not act on jitter or `fec_hint`, and the loss fields are not yet fully
  separated by cause.
- **Burst-FEC capability (B7, partial).** Capability bit 4 (`BURST_FEC`) is
  negotiated; burst parity is used only when both peers advertise it,
  otherwise the sender falls back to strip-local XOR
  (`crates/prism-sdk/src/config.rs`, `sender.rs`, `receiver.rs`). §8.7 and
  §13.1 are updated. Unit test `burst_fec_requires_both_peers` and integration
  test `burst_fec_falls_back_when_the_peer_is_xor_only`. The SDK handshake
  default is now 8 s and §8.6 no longer promises 14 attempts beyond that
  budget. CLI `auto` codec asymmetry remains open.
- **DF + message-too-large (B2, implemented).** `prism-platform` sets
  fragmentation prevention at socket open (IPv4 DF / `IP_MTU_DISCOVER` on
  Linux, `IP_DONTFRAG` on macOS/BSD, `IP_DONTFRAGMENT` on Windows; IPv6
  `IPV6_DONTFRAG` where available) and fails `open` closed if the OS refuses.
  Send `EMSGSIZE`/`WSAEMSGSIZE` maps to the new `Status::MessageTooLarge`
  (-107, spec 10.1) instead of generic `ERR_IO`. Compile-checked for
  Linux/Windows targets; no routed-path capture yet.
- **Correlated MTU probe (B3, partial).** `MTU_PROBE` bodies now carry
  `u16 probe_id` after the width and are answered by `MTU_PROBE_ACK` (0x9,
  capability `MTU_PROBE_ACK`) echoing id+width; only a matching ack confirms
  a width (`Session::confirmed_mtu_width`), one probe is outstanding at a
  time, and `tick` retransmits it at most three times at 200 ms intervals.
  Still open: the automated search strategy (binary search / black-hole
  lowering), applying a confirmed width (requires rebuilding media state on
  both peers), and aggregate/circuit-breaker policy.
- **Still open:** circuit breaker and aggregate budget, full loss/freshness
  semantics, and independent non-Rust wire verification.

## 3. Recommended managed-network profile (opt-in)

RFC 8085 §3.1.9 permits omitting congestion control when capacity is reserved,
under explicit conditions; §3.6 expects limited-applicability specifications to
explain operational safety; uncontrolled operation SHOULD NOT be the default.
The following is a proposed PRISM profile, not a qualified one.

- **Explicit selection.** The profile is disabled by default and requires a deliberate configuration. Being on a LAN never selects it: LAN location alone does not establish reserved capacity.
- **Reserved capacity.** An operator-verified path-capacity figure is recorded with the deployment configuration. The application enforces an aggregate per-destination budget from that figure; media, parity, control, feedback, and probes all count against it.
- **Admission.** The application owns admission across concurrent sessions. Per-destination budgets are shared explicitly between sessions, never as hidden process-global state, and admission is rechecked on every new or resumed session.
- **Containment.** A circuit breaker suspends bulk media after three consecutive one-second intervals with no fresh feedback or no useful delivery progress while media is outstanding. Bounded control traffic continues, and the five-second session-silence timeout still ends the session. Recovery requires a fresh successful session and explicit rate admission.
- **Documented applicability.** The profile's conditions, budget source, and failure behavior are stated wherever it is configured. A QUIC DATAGRAM mapping remains a separate future transport-profile decision, not part of this profile.

## 4. Contracts to specify

**4.1 Literal wire vectors.** Correct the byte table and define byte order,
field widths, length units, and sequence-wrap comparison limits. Publish literal
expected bytes (not only Rust round trips) for DATA, PARITY, FEEDBACK,
FEEDBACK_EXT, CONTROL, and P3 TLVs, verified by an independent decoder using the
repository's locked test tooling. Extensions carry their own vectors and
capability gates. Where only documentation is wrong, retain current wire bytes.
Worked size chain from inspection: authenticated media is W + 40 UDP payload
bytes, W + 68 IPv4 bytes, or W + 88 IPv6 bytes; a CONTROL body of B bytes is
B + 44 UDP payload bytes. A probe that tests media width W therefore needs
B = W − 4. On a routed 1280-byte path with ordinary headers, W ≤ 1212 (IPv4) or
W ≤ 1192 (IPv6).

**4.2 Capability negotiation.** Specify which capabilities are negotiated
(codec bits, FEC identifiers, burst parity, probe acknowledgment, cookie and
feedback support), what an unknown or absent capability does, and the versioned
extension process. Burst FEC must fall back to strip-local XOR. CLI `auto` must
offer only codecs actually available on both sides. Existing identifiers are
documented without renumbering; allocation ownership follows RFC 8126 §§2.2–2.3.
Port-registration status was not established by this review.

**4.3 MTU discovery acknowledgment.** §8.9 defines the probe request but no
acknowledgment or width-update exchange. Add a capability-negotiated reply
carrying the probe identifier and tested size, and define how a confirmed size
updates both peers. KEEPALIVE keeps its empty payload and its outgoing
control-sequence meaning. Test the entire encoded datagram including padding.
Probe loss must not become an ordinary media-loss sample. Finalize W before
constructing media state; a later path shrink requires pausing media and
renegotiating/rebuilding both peers, because receivers reject a different W.

**4.4 Clock and lifecycle contracts.** Keep session state independent of wall
clocks: timers run on a caller-provided monotonic clock, and transport timers are
distinct from playout deadlines. Produce one authoritative lifecycle table
covering the eight-second initiation budget as the end-to-end default, the
250/500/1000/2000 ms LAN retry schedule, one-second confirmation, one-second idle
keepalive, and five-second silence. Define which received events refresh
activity and how lost, duplicate, or reordered control datagrams affect
transitions. Expose a poll/tick contract with a next-deadline hint; a zero
timeout must attempt to consume queued data and return bounded work without
waiting. Application cancellation may end an attempt earlier.

**4.5 Feedback semantics.** Define PRISM's own sampling point, timestamp units,
smoothing, saturation, and reporting interval for jitter, and report separately:
original-packet delivery, parity overhead, repair counts, incomplete-strip
expiry, whole-frame loss, and feedback freshness. An entirely unobserved strip
cannot yield an exact packet-loss count without additional sender information.
RTP supplies design vocabulary only: RFC 3550 §6.4.1 for loss/jitter/RTT report
fields, RFC 4585 §3.2 for bounded early feedback, §6.2.1 for selective repair
requests, and §6.3.1.1 for congestion-aware picture refresh.

## 5. Roadmap

1. **R0 — Freeze the contract.** Requirement matrix per profile; corrected byte table; literal vectors; one lifecycle table; registry reconciliation.
2. **R1 — Managed profile plumbing.** Explicit opt-in configuration, operator budget, shared per-destination admission, aggregate accounting.
3. **R2 — Emission control.** Connect negotiated opening/steady limits to the pacer; bound bursts and queue age; include repair and control traffic.
4. **R3 — Path safety.** Enforce DF/fragmentation prevention per family, propagate message-too-large and OS details, then add probe acknowledgment and DPLPMTUD search/black-hole recovery.
5. **R4 — Feedback and breaker.** Complete measurements, freshness, and containment thresholds.
6. **R5 — Driver and polling.** Fix zero-timeout polling; make idle hub paths service timers and control traffic.
7. **R6 — Independent verification.** Vector verifier plus deterministic fault matrix (loss, duplication, reordering, reduced capacity, MTU shrink, delayed feedback, peer restart).
8. **R7 — Qualification.** Three-minute 1080p60 field gate, then a 24-hour soak; platform and hardware-codec claims only where actually executed.

## 6. Measurable acceptance

1. Actual emission, including repair overhead, stays at or below the lower negotiated opening/steady limit and the managed budget.
2. On a routed 1280-byte IPv4/IPv6 path with ICMP blocked: no emitted IP fragments; probes confirm only their own tested sizes; media fits the discovered bound; delayed unrelated KEEPALIVEs confirm nothing.
3. An oversized send produces an actionable message-too-large outcome, never silent fragmentation.
4. Independent implementations agree byte-for-byte on all baseline vectors, negotiation results, and declared error outcomes; legacy peers use the documented fallback.
5. `recv_frame(0)` with queued data returns it promptly; with an empty queue it returns without sleeping; a partial frame keeps valid state until its explicit expiry.
6. With feedback interrupted, bulk media pauses within three reporting intervals; recovery requires admission. Keepalives preserve an idle session past five seconds; a disconnected peer times out and releases resources.
7. Injected loss and jitter are reflected in the specified feedback fields; breaker and budget counters are observable.
8. Session memory and queues stay within configured limits and buffers are released after close or failure.
9. Only profiles that meet their recorded latency, completion, and zero-silent-corruption thresholds are advertised; all others remain unqualified.

## 7. Evidence status

| Evidence | Status | Notes |
| --- | --- | --- |
| Static source inspection | Recorded | This document's baseline; pre-fix. |
| Runtime reproduction of B1–B8 | Partial | B6's zero-timeout path fixed and covered by an SDK integration test; B4 documented with a literal vector; B2/B3 and the rest remain. |
| Required build/test gates | Partial (macOS arm64) | 2026-12-20: `cargo test --workspace --all-targets`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo fmt --all --check`, and the four-suite Noise interop verifier passed. Five fuzz harnesses ran 50,000 inputs each without a crash, but libFuzzer reported no coverage instrumentation, so this is execution evidence only. Linux/Windows, release profile, Miri (no nightly toolchain installed), and recorded CI run URLs remain pending. |
| Independent wire vectors | Partial | Literal DATA header vector added as a Rust test; verification by a non-Rust decoder is still pending. |
| IPv4/IPv6 path and fragmentation captures | Pending | Requires routed-path setup; the DF socket option is still unimplemented. |
| Impairment, idle/resume, reconnect matrix | Partial | Zero-timeout polling covered; idle hub, impairment, restart, and reconnect cases remain pending. |
| Three-minute field gate and 24-hour soak | Pending | Requires hardware and sustained environment. |
| Native macOS/Linux/Windows and hardware codec runs | Partial | macOS local runs above; Linux, Windows, and hardware codecs pending. |

No profile in this document is qualified. Update these statuses only with
evidence produced by an actual run.

## 8. Sources

- RFC 8085, *UDP Usage Guidelines*; RFC 8899, *Packetization Layer Path MTU Discovery for Datagram Transports*.
- RFC 3550, *RTP*; RFC 4585, *Extended RTP Profile for RTCP Feedback*.
- RFC 9000, *QUIC*; RFC 9002, *QUIC Loss Detection and Congestion Control*; RFC 9221, *QUIC DATAGRAM*.
- RFC 2119 and RFC 8174, *Requirement Keywords*; RFC 8126, *IANA Considerations Sections*.
- RFC 9110, *HTTP Semantics*; RFC 9293, *TCP*; RFC 2026 and RFC 6410, *Internet Standards Process and Maturity*.
- Repository: `prism-specification.md`, `docs/api-contracts.md`, `rules/project.md`, and the source paths cited above.

## Adaptive video qualification

On a macOS host with VideoToolbox, run the explicit UHD hardware checks.

```sh
cargo test --locked -p prism-hw --release --test uhd_loopback prism_loopback -- --ignored --skip sustained --test-threads=1
```

These checks run one native 10-bit HEVC 4:2:2 picture at 3840×2160 and
7680×4320 through encode, P3 negotiation, UDP transfer, reassembly and
VideoToolbox decode. They verify negotiated access-unit limits, dimensions
and output format. They do not measure sustained throughput.

For a short, independent packet-loss sweep at 1080p60, build the release CLI
and run the following for each selected clip. Omit `--input` for the synthetic
source. The synthetic pattern uses less bandwidth than complex video.

```sh
cargo build --locked --release -p prism-cli
for loss in 0 0.001 0.005 0.01 0.03 0.05; do
  target/release/prism selftest --codec hevc422 --adaptive --frames 120 \
    --drop-rate "$loss" --mbps 25 --input clip.mp4 --json
done
```

The output reports delivery, latency for decoded pictures, per-plane PSNR,
repaired and expired strips, and locally measured send deadline misses.
Release qualification also requires bursts and bandwidth changes, real Wi-Fi,
at least three minutes per profile, a 24-hour run, motion quality inspection
and concurrent sessions. Platform cross-compilation checks do not qualify a
hardware driver or a device.

Run the 1080p60 hardware soak test for three minutes with the default duration
or set `PRISM_SOAK_SECONDS=86400` for a 24-hour run. The test keeps a single
P3 session open, paces frames at 60 FPS and measures decode latency against
the scheduled capture time. Its four repeating synthetic pictures exercise
transport and device stability.

```sh
cargo test --locked -p prism-hw --release --test uhd_loopback \
  videotoolbox_sustained_prism_loopback -- --ignored --nocapture
```

### Local hardware evidence

The Apple M6 macOS 27.3 release run decoded one UHD picture at each resolution.
The 1080p60 three-minute soak decoded 10,800 of 10,800 pictures. Its scheduled
capture-to-decode p95 was in the 17.5 ms histogram bucket, above the 16.67 ms
goal, with 26 local transmission deadline misses.

The short synthetic loss sweep decoded 120 of 120 pictures at configured
loss rates through 3%, and 117 of 120 at 5%. The 0.1% run dropped zero
datagrams, so it did not exercise recovery. The test measures latency only
for successfully decoded pictures. These results apply to UDP loopback on
this device and the tested synthetic source.

### Native live monitor

On macOS, open the desktop demo to compare the test source and the decoded
picture as Prism transports it over UDP loopback.

```sh
cargo run --locked --release -p prism-live-demo -- --resolution 1080p
```

Use **Stop** to change the resolution, target FPS, codec, or simulated packet
drop, then select **Start test**. HEVC hardware mode offers 720p, 1080p, 1440p,
4K and 8K. Software codecs use 1080p. Device setup errors appear in the window.
Use `--input FILE` to loop a local video through FFmpeg. A timed smoke run
requires the receiver to decode at least one frame.

```sh
cargo run --locked --release -p prism-live-demo -- --resolution 4k --seconds 8
cargo run --locked --release -p prism-live-demo -- --resolution 8k --seconds 8
```

Both previews are scaled for the window. The receiver label shows the native
decoded dimensions. Decoded FPS is measured from receiver frames. Latency is
the time from source acquisition to decode, measured over the last 240
decoded pictures. It excludes monitor scan-out. The selected target FPS and
the actual decoded FPS are displayed separately.

To save the actual rendered window, add `--screenshot FILE.png` with a new
output path. Capture waits for a decoded preview. For example:

```sh
cargo run --locked --release -p prism-live-demo -- \
  --resolution 8k --seconds 8 --screenshot /tmp/prism-demo-8k.png
```

### Real-footage debug run

The optional local demo bundle includes a 15-second silent excerpt from
[Rialto Beach Waves 2022, by Sea Cow](https://commons.wikimedia.org/wiki/File:Rialto_Beach_Waves_2022.webm)
under [CC BY-SA 4.0](https://creativecommons.org/licenses/by-sa/4.0/). The excerpt
starts five seconds into the original and is encoded as HEVC at the original
3840 × 2160 and 30 FPS. The original and the excerpt stay under the ignored
`visual-test-out/` directory. The demo bundle uses the clip at 30 FPS with a
fixed encoder target by default. Use `--adaptive` to enable the controller or
`--synthetic` to select the generated source explicitly.

```sh
cargo run --locked --release -p prism-live-demo -- \
  --input visual-test-out/live-demo/real-footage/rialto-beach-waves-demo.mp4 \
  --resolution 4k --fps 30 --fixed-rate
```

Use **Debug** to inspect source read, encode, send and decode timing. The panel
also shows pacing, repair mode, feedback age, IDR activity, encoded frame size,
access-unit limits and received frame timestamps. Software send timing includes
encoding. UDP attempted rate includes packets suppressed by the simulated drop
setting. Per-stage p95 values describe independent sample distributions.

The short loopback run with the real clip completed at 4K30 using a fixed
encoder target. The adaptive 4K run showed long keyframe send times and expiry.
The file-input path can expose bandwidth and burst behavior that the synthetic
test pattern does not exercise.

### Adaptive playback stability on real footage

The adaptive keyframe pacing change uses the same local Rialto Beach excerpt
and default bundled input as the real-footage debug run. Before and after
measurements below use the same 12-second window on macOS UDP loopback.

| Profile | Before decoded / sent | After decoded / sent | Capture-to-decode p95 before → after |
| --- | ---: | ---: | ---: |
| 4K30, no injected loss | 12 / 30 | 299 / 301 | 210.8 → 79.8 ms |
| 1080p60, 1% configured packet drop | 60 / 90 | 702 / 710 | 36.4 → 10.0 ms |

These are individual runs. Latency is reported for decoded pictures and the
demo reports a rolling sample window. A 30 FPS source is rate-converted for
the 1080p60 run. The loopback measurements leave Wi-Fi and long-duration
qualification open.

```sh
cargo run --locked --release -p prism-live-demo -- \
  --input visual-test-out/live-demo/real-footage/rialto-beach-waves-demo.mp4 \
  --resolution 4k --fps 30 --adaptive --seconds 12
cargo run --locked --release -p prism-live-demo -- \
  --input visual-test-out/live-demo/real-footage/rialto-beach-waves-demo.mp4 \
  --resolution 1080p --fps 60 --adaptive --drop-rate 0.01 --seconds 12
```

A separate 32-second run allowed the 15-second excerpt to loop. The 4K30
receiver decoded 816 of 819 sent pictures without injected loss. The
1080p60 receiver decoded 1,890 of 1,902 with a configured 1% packet-drop
rate. The final rolling p95 values were approximately 87.1 and 11.9 ms,
respectively.
