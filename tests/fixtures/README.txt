Test fixtures
=============

Use synthetic data. Never add real identities, credentials, pairing records,
or private captures.

  noise.json       Fixed synthetic seeds from the independent verifier
                   (../interop/verify_noise_interop.py). Checks handshake
                   outputs against the reference implementation.
  pairing-v1.txt   Literal v1 record with repeated-byte public keys and no PSK.
                   Checks parsing and serialization.

Literal packet and strip bytes live next to the tests in
../../crates/prism-media/src/p1/wire.rs,
../../crates/prism-media/src/media/wire.rs,
../../crates/prism-session/src/negotiation.rs, and
../../crates/prism-media/src/codec/lossless/mod.rs. They cover wire packing,
recovery, profile selection, and strip coding.

PXV tests in ../../crates/prism-sdk/src/pxv.rs cover the header, plane order,
and timestamps for i422 and NV12. The mixed-revision tests in
../../crates/prism-sdk/tests/mixed_revisions.rs construct four 1080p frames
with synthetic luma bands, distinct chroma values and 90 kHz timestamps
913, 2413, 3913 and 5413. The header and samples are written independently
of the SDK and compared byte for byte in both transfer directions.

The workflow at ../../.github/workflows/ci.yml runs the workspace tests and
the independent verifier. Change expected bytes only for a deliberate format
change or an update to the independent reference.

The SDK restart test queues a synthetic P2 control header on both fresh
ports. Its session ID begins with the numeric cookie challenge subtype.
The relay discards the confirmation and forwards only the first data
packet. The receiver must deliver the original picture without repair.
An independent datagram test uses a third loopback port, a datagram one
byte past the Prism receive capacity and an empty datagram. A poll with
zero timeout has a shared budget of 256 packets across completed strips.

Studio uses deterministic moving 1080p bars with diagonal luma detail,
seeded low-amplitude noise and a high-contrast grid in
VideoFrame::synthetic_detail_1080p in ../../crates/prism-sdk/src/frame.rs.
The acceptance test in ../../crates/prism-sdk/tests/studio_quality.rs and
the rate study use the same generator. Both use the scoring code in
../../crates/prism-sdk/tests/support/studio_scene.rs. The optional detail
timing source reuses the generator at offsets 0 and 1. Constant black and white
images give independent metric checks. sdk_integration.rs uses two literal
G8 packet counts and two fragmented LPCM16 payloads delivered out of
presentation order across PTS wrap. The media tests interleave four
sequences across sequence wrap, repeat fragments, and check that malformed
input cannot evict a valid partial frame.
The packed inverse quantizer test uses a code, its complement, the
largest code and zero for each width and truncation. It compares all
four lanes with an independent finite sum. Fixed unary codes exercise a
byte boundary, the maximum legal length and a missing terminating bit.
The flat Y=64, Cb=Cr=128 Studio strip has 60 nonzero DC coefficients at
11 bits. Its first precinct uses 23 bytes of unary lengths. Repeated rows
use vertical prediction with zero length bytes until the next slice.
Width tests cover all pairs of widths from 0 through 15 and every
truncation, including incomplete groups. One changed DC width among
15 groups needs nine bits for the first eight widths and zero for the rest.
The Studio filter test puts adjacent tiles of range three and four next
to a partial row. nv12.rs checks unequal plane padding with marker 99
and distinct chroma rows for the full-size hardware conversion.
The independent Studio decoder check uses bars at offset seven with a
720-column diagonal gradient and the moving detail scene at frame three.
SVT-JPEG-XS decodes both sets in Main 422.10 and High 444.12 with
4:2:2 sampling. High runs with both Annex H and the publisher weights.
The test compares every Y, Cb and Cr sample at strip heights 16, 128, 144 and 136, covering the final partial slice.
The Rust decoder tests also use a centered constant strip and high-entropy
planes generated from 0x10203040 with a fixed linear congruential sequence.
The general oxideav decoder supplies the expected bytes for those planes.
Storage tests cycle centered gray through each Studio height over planes
initially filled with 13 or 255. The encoder test replaces the top strip
with gray and restores its original samples. Both check allocation reuse.
Repeated-row cases alternate two different rows and perturb individual
samples at vertical transitions. They compare encoded bytes with full
lifting and decoded planes with the independent general decoder.
The delayed-strip relay retains every packet of strip eight until the
next picture reaches the receiver. The Studio and Native tests check that
the held region matches the previous displayed picture on all three planes
and that the late release cannot replace the subsequent complete picture.
The Actions driver alternates the first two synthetic pictures and samples
every other chroma row for NV12. ../../tools/test-qualification.py supplies
handwritten timing records with clock uncertainty, drops and duplicates.
Four simultaneous unicast paths carry 300000, 310000, 320000 and 305000
bytes per frame. Only the third exceeds 150 Mbps at 60 fps. Their total
is 592.8 Mbps and their counters must remain separate.
The paired comparison test uses eight alternating pairs with p50 lower
by 1 ms, p95 unchanged and p99 higher by 1 ms. It also changes one
workload field at a time and rejects missing or swapped runs.
The High wavelet study scores frames zero and three against the original.
A 128-row gradient in the media tests checks that every four-row precinct
is visited and a no-op adjustment produces identical bytes. Groups
[21,-21,21,-21] and [16,0,0,0] have different costs at truncation four.

The macOS VideoToolbox hint study reuses the first two synthetic luma
planes clamped to 16..235 with constant 128 chroma and consecutive PTS
multiples of 1500. It submits 220 frames in each trial at 60 fps.
One late sender start adds 16 ms to scheduled latency. Two half-millisecond
codec stages are subtracted only for serial access units.

live.rs uses disposable per-viewer identities, synthetic payloads, LPCM16
zero samples and a three-byte opaque Opus packet. live_profiles.rs uses
minimal NAL headers for parser boundaries only. live_interop.rs generates
41 testsrc2 NV12 pictures with FFmpeg and sends each complete x264 or x265
access unit through Prism. The independent decoder checks geometry, frame
count, frame types, profile, 4:2:0 format, limited range and all three
BT.709 fields. Each subsequent IDR starts a fresh FFmpeg decode of its
GOP. Every resulting NV12 byte must match uninterrupted playback. The
same checks apply to the 640x360 preview. Platform tests inspect requested
media attributes on Windows and V4L2 control IDs and color substitutions
on Linux. The V4L2 layout test puts two bytes of padding after each
four-byte row of a 4x2 NV12 picture. Guard values verify the mapping
boundary and a short row fails before any write. Rational periods cover
60/1, 30/1 and 60000/1001 including equivalent unreduced fractions.
A Windows event queue supplies two input requests, a marker and
one output notification. The test checks that an early input request is
retained exactly once and errors and a timeout terminate the wait.
Hardware comparison uses the same source
and the same 8x8 SSIM-Y definition. It checks each platform decode against
FFmpeg luma and interleaved chroma, including both replicated chroma rows.
Refresh testing reports a failed second picture and measures the third
picture at 1,500 ticks per main or 3,000 per preview interval. Temporary
media stays in memory. The separate wrap check inside the bidirectional
test submits luma levels 32, 72, 112, 152 and 192 with neutral NV12 chroma,
starting two frame intervals before the 32-bit clock wraps. The fourth
picture requests an IDR. All five PTS values and center samples must match
within four luma levels and zero timestamp error. On macOS the native
case reuses a 420v surface with Y=77, U=96 and V=148 for 22 pictures.
An incompatible surface immediately before the last picture must fail
and force a new IDR on the next valid submission.

The two-viewer example in ../../crates/prism-sdk/examples/studio.rs uses
one synthetic picture at index one, 800 stereo silence samples and the
ASCII label Camera 1. Both peers send independent Tally states. The example
checks the combined state and both receivers' audio and video timestamps.

Discovery uses 256 distinct instance names that share one display label.
At capacity a new instance is ignored, an update replaces its own record,
and a withdrawal, unsupported rendition or zero port removes it. On Linux,
two independent mDNS daemons use an ephemeral test port and IPv4 loopback
to register and withdraw a preview on 127.0.0.1:5291. Neither daemon needs
an actual camera or any pairing material.

Late audio uses two 3,200-byte frames of test bytes at timestamps
2^32 - 1500 and zero. The second arrives first. Video sent during an
audio poll must survive until the following receive or explicit expiry.
The diagnostic relay reads the public message type and fragment index.
Synthetic timing traces cover a 2 ms and an 11 ms wait, including a
missed 60 Hz deadline that video alone would have met.

The Tally loopback omits the first status update, then omits the first
confirmation after rekey. Polling must refresh the first loss. On rekey,
the first authenticated Tally must both confirm the new session and set
both bus flags before the next picture. An independent control test also
checks that metadata cannot carry over from an earlier session.

The Ubuntu switcher test derives a 640x360p30 preview from even frames
of the 41-picture 1080p60 input. It publishes x265 program and x264 preview
on separate loopback listeners and resolves each with mDNS. A backup
monitor subscribes at program frame 20, takes program at frame 30 and
continues after the first subscriber closes. The origin is 2^32 - 45000
ticks. Both renditions wrap to zero at the takeover, with audio sample
frame 24000. The cadence tests check the first five intervals at 60000/1001
fps and positions at 1001 seconds and 72 hours using integer arithmetic.
The switcher test checks both Tally buses, per-session numbering, the shared 90 kHz timeline, 48 kHz stereo
silence, metadata, each encoded access unit and the independent FFmpeg
decode of the remaining program and preview. It uses acknowledgements
between pictures and cannot establish sustained frame rate.

The hosted rollover test requests two rotations and crosses a 32-bit PTS
wrap halfway through the trial. A 12-frame synthetic timing trace requests
after frames 123 and 129. Both complete on the next picture in 16 ms.
The parser checks the three audio blocks around frame 126, rejects missing
transitions and fails recovery at exactly 80 ms.

The two-level transform uses an independent four-row vector with constant
row values 128, 130, 132 and 130. The coarse DC and vertical residual
are 28 and 56 with four fractional bits. Fixtures also cover the literal
High 444.12 marker, ten packets per precinct, non-flat pictures, a
short last slice and both component widths in reused storage. Alternating
four-row inputs change one sample near each vertical lifting boundary.
Encoding with reuse must match full transform bytes, and decoding with
slice reuse must match full inverse lifting through the last line.

The repair schedule test uses 3,704, 29,630 and 33,333 bytes, a 1,390-byte
fragment and interleaved G8 parity. It compares all 56 authenticated
datagrams against the ordinary sender after sorting. Removing each of
the 52 possible five-packet runs in turn must leave all three original
strips exactly recoverable. The schedule also covers G4, G16 and G32
with unequal final groups, short payloads and error propagation.

The release SDK test sends four synthetic detail pictures at 225,000
and 250,000 bytes to two loopback viewers, testing each budget in both
Main and High. The second subscriber uses
cross-strip interleaving. Both sessions must deliver identical decoded
planes, timestamps, coded byte counts, packet totals and payload sizes.

Native row reuse covers all five codec IDs, row periods 1, 2, 3, 4
and 8, a single changed sample, different per-row padding and truncation.
Both the sizing pass and emitted bytes must match the full block codec.
The T4 fixture repeats identical samples with decimal and predictive
tags before an ineligible decimal run. Identical two-bit residual bytes
in a second vector must increment each row's samples from 1 through 6.

Studio feedback tests hold the G8 base constant and exercise G4 selection
at the 250 ms age, 10 per thousand loss and 8,333 us jitter boundaries.
Moving 2,400 bytes across a strip boundary changes the repair cost with
the same total. The larger profile must respect the same 150 Mbps cap.

The connected UDP test uses three ephemeral loopback sockets for each
address family. The peer exchanges picture and ack. A different socket's
datagram must not be delivered. The subscription rekey case runs with
both the default and connected sender.
