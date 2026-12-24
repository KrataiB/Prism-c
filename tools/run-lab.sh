# Runs only inside the private two-host qualification job.
set -u
frames=10800
streams=1
viewers=1
fps=60
if [[ "$MODE" == preview ]]; then fps=30; fi
suffix=
if [[ "$RUNNER_OS" == Windows ]]; then suffix=.exe; fi
case "$EXPERIMENT" in
    lan) ;;
    fanout) viewers=4 ;;
    four-streams) streams=4 ;;
    soak-26h) frames=$((26*3600*fps)) ;;
    soak-72h) frames=$((72*3600*fps)) ;;
    *) exit 2 ;;
esac
python3 -I tools/qualify.py "$RUNNER_TEMP/performance$suffix" "$MODE" --profile performance \
    --frames "$frames" --role "$ROLE" --streams "$streams" --viewers "$viewers" --gate
echo "$?" > "$LAB_WORK/result"
mv "$LAB_WORK/result" "$LAB_WORK/status"
