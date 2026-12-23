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
