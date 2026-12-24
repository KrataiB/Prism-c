"""Check locked Cargo metadata and active guides in the CI checkout."""

import json
import re
import sys
from pathlib import Path


libraries = {
    "prism", "prism-core", "prism-crypto", "prism-media", "prism-session",
    "prism-platform", "prism-sdk", "prism-hw",
}
binaries = {
    "noise-vector": {"noise-vector"},
    "prism-bench": {"prism-bench"},
    "prism-fuzz": {
        "fuzz_p1_header", "fuzz_p2_header", "fuzz_lossless_decode",
        "fuzz_tlv_negotiation", "fuzz_annexb_split",
    },
}
metadata = json.load(sys.stdin)
packages = {p["id"]: p for p in metadata["packages"]}
members = [packages[key] for key in metadata["workspace_members"]]
names = sorted(p["name"] for p in members)
if names != sorted(libraries | binaries.keys()):
    sys.exit(f"Unexpected workspace members: {names}")
for package in members:
    name = package["name"]
    targets = package["targets"]
    if name in libraries and not any("lib" in t["kind"] for t in targets):
        sys.exit(f"Missing library target for {name}")
    bins = {t["name"] for t in targets if "bin" in t["kind"]}
    if bins != binaries.get(name, set()):
        sys.exit(f"Unexpected binary targets for {name}: {sorted(bins)}")

if any(Path("apps").rglob("Cargo.toml")):
    sys.exit("Unexpected application package in checkout")

retired = re.compile(
    r"\bapps/|\bprism-(?:cli|web|live-demo)\b|target/(?:debug|release)/prism\b(?!-)"
    r"|\bprism(?:\.exe)?\s+(?:send|recv|selftest|loopback|pack|info|play|identity|pair|discover|doctor|bridge|studio)\b"
    r"|(?:getting-started|obs-ffmpeg|phone-camera)\.txt|visual-test\.sh"
    r"|verify_(?:bridge_interop|bridge_shutdown|discovery_shutdown|lossless_nv12|mixed_revisions)\.py"
)
examples = ("apps/old", "prism-cli", "docs/phone-camera.txt",
            "prism recv --from camera", "prism send --to studio")
if not all(retired.search(s) for s in examples) or retired.search("use prism_sdk::Sender"):
    sys.exit("Retired reference self-check failed")

guide_link = re.compile(
    r"(?<![\w./-])((?:\.\./)+(?:[\w.-]+/)*[\w-]+\.(?:toml|md|txt|rs|py|sh|yml)"
    r"|[a-z][\w-]*\.txt)(?![\w/-])"
)
sample = "../crates/one/src/lib.rs, migration.txt. See ../../.github/workflows/ci.yml"
if guide_link.findall(sample) != [
    "../crates/one/src/lib.rs", "migration.txt", "../../.github/workflows/ci.yml"
] or guide_link.search("https://example.com/old.txt"):
    sys.exit("Guide link self-check failed")

readme = Path("README.md").read_text(encoding="utf-8")
for guide in Path("docs").glob("*.txt"):
    if f"]({guide.as_posix()})" not in readme:
        sys.exit(f"Missing README link to {guide}")

files = [Path("README.md"), Path("CONTRIBUTING.md"), Path("SECURITY.md"),
         Path("tests/fixtures/README.txt"), *Path("docs").glob("*.txt")]
for folder in ("tools", "tests/interop", ".github/workflows"):
    files.extend(p for p in Path(folder).rglob("*") if p.suffix in {".py", ".sh", ".yml", ".yaml"})
for path in files:
    if path.resolve() == Path(__file__).resolve():
        continue
    for number, line in enumerate(path.read_text(encoding="utf-8").splitlines(), 1):
        # Only the isolated historical checkout builds the old executable.
        if (path == Path(".github/workflows/ci.yml")
                and line.strip() == '--manifest-path "$work/reference/Cargo.toml" -p prism-cli'):
            continue
        if retired.search(line):
            sys.exit(f"{path}:{number} refers to a retired application or guide")
        if path.suffix == ".txt":
            for link in guide_link.findall(line):
                target = (path.parent / link).resolve()
                if not target.is_relative_to(Path.cwd()) or not target.is_file():
                    sys.exit(f"{path}:{number} missing guide target {link}")
        if path.suffix == ".md":
            for link in re.findall(r"\]\(([^)#]+)", line):
                if "://" not in link and not (path.parent / link).exists():
                    sys.exit(f"{path}:{number} missing link target {link}")
