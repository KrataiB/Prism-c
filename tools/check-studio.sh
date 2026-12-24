#!/usr/bin/env bash
# The caller checks out the pinned SVT-JPEG-XS source in svt-reference.
set -euo pipefail

export PRISM_SVT_WORK
PRISM_SVT_WORK=$(mktemp -d "$RUNNER_TEMP/prism-svt.XXXXXXXX")
trap 'rm -rf -- "$PRISM_SVT_WORK"' EXIT
cmake -S svt-reference -B "$PRISM_SVT_WORK/build" -DCMAKE_BUILD_TYPE=Release \
  -DBUILD_SHARED_LIBS=OFF -DCMAKE_OUTPUT_DIRECTORY="$PRISM_SVT_WORK/bin"
cmake --build "$PRISM_SVT_WORK/build" --target SvtJpegxsDecApp --parallel 3
cargo test --release --locked -p prism-sdk --features jpegxs --lib studio_decodes_with_svt -- \
  --ignored --color never --show-output | tee "$PRISM_SVT_WORK/results"
python3 -I tools/require-tests.py < "$PRISM_SVT_WORK/results" \
  codec::studio_reference::studio_decodes_with_svt
