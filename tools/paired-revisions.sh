#!/usr/bin/env bash
# The runner checks out a pinned reference next to the workflow sources.
set -euo pipefail

work=$(mktemp -d "$RUNNER_TEMP/prism-pair.XXXXXXXX")
trap 'rm -rf -- "$work"' EXIT
reference="$GITHUB_WORKSPACE/pair-reference"
baseline=$(git -C "$reference" rev-parse HEAD)
candidate=$(git -C "$GITHUB_WORKSPACE" rev-parse HEAD)
test "$candidate" = "$GITHUB_SHA"
test "$baseline" != "$candidate"
mkdir "$work/base" "$work/current"
(
    cd "$reference"
    RUNNER_TEMP="$work/base" bash "$GITHUB_WORKSPACE/tools/build-endpoint.sh" performance "$MODE"
)
RUNNER_TEMP="$work/current" bash tools/build-endpoint.sh performance "$MODE"

measure_revision() {
    python3 -I tools/qualify.py "$work/$1/performance" "$MODE" --profile performance \
        --frames "$FRAMES" --built-from "$2" | tee -a "$work/trials"
}

for round in 1 2 3 4; do
    echo "Two matched pairs, round $round"
    measure_revision base "$reference"
    measure_revision current "$GITHUB_WORKSPACE"
    measure_revision current "$GITHUB_WORKSPACE"
    measure_revision base "$reference"
done
python3 -I tools/compare-endpoints.py --paired "$baseline" "$candidate" \
    < "$work/trials" | tee -a "$GITHUB_STEP_SUMMARY"
