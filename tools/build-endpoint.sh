# Build a single executable containing both roles. Leave Cargo output intact.
set -euo pipefail
profile=$1
case "$profile" in release|compact|performance) ;; *) exit 2 ;; esac
features=()
package=prism-hw
example=qualify_live
case "$2" in
    studio|studio225|studio-high|studio-high225) features=(--features studio) ;;
    avc|hevc|preview) ;;
    i422|nv12) package=prism-sdk; example=qualify ;;
    *) exit 2 ;;
esac
cargo build --locked -p "$package" --example "$example" --profile "$profile" \
    ${features[@]+"${features[@]}"}
src="target/$profile/examples/$example"
output="$RUNNER_TEMP/$profile"
case "$RUNNER_OS" in
    macOS)
        cp "$src" "$output"
        strip -x "$output"
        codesign --force --sign - "$output"
        codesign --verify "$output"
        test "$(lipo -archs "$output")" = arm64
        otool -L "$output" | tail -n +2 | awk '$1 !~ /^\/(usr\/lib|System\/Library)\// {print; exit 1}'
        ;;
    Linux)
        cp "$src" "$output"
        strip --strip-debug "$output"
        ldd "$output" | awk '/not found/ {exit 1} /=>/ && $3 !~ /^\/(usr\/)?lib(64)?\// {print; exit 1}'
        ;;
    Windows)
        # The MSVC release linker writes debug symbols to a separate PDB.
        cp "$src.exe" "$output.exe"
        output="$output.exe"
        llvm-readobj --coff-imports "$output" | awk '/Name:/ {print $2}'
        ;;
    *) exit 2 ;;
esac
wc -c < "$output"
