# Contributing to Prism

For day-to-day use, start with the [user guides](README.md#use-prism). Before changing the project, read the [project rules](rules/project.md).

## Development setup

Install [Rust through rustup](https://rustup.rs/). The repository pins the
toolchain in [rust-toolchain.toml](rust-toolchain.toml). The independent Noise
check in GitHub Actions uses CPython 3.11 or newer and the dependencies in
[tools/requirements-dev.txt](tools/requirements-dev.txt).

<a name="code-layout"></a>
<a name="style"></a>

## Work on a change

1. Work on `main` and preserve existing changes. Use English for code and docs.
2. Put unit tests beside the code and integration tests in the owning crate. Add a regression test before changing nontrivial behavior. For wire behavior, cite the relevant [specification](prism-specification.md) section.
3. Keep platform I/O in the adapters. Applications use public APIs. See [API contracts](docs/api-contracts.md) for ownership, time, and error handling.
4. Update the applicable guides and fixtures. Keep real identity files, credentials, and captures out of Git and CI artifacts. [Fixture policy](tests/fixtures/README.md)

## Tests

Run repository verification in GitHub Actions for the commit being reviewed. The [CI workflow](.github/workflows/ci.yml) defines formatting, Clippy, workspace tests, JPEG XS, interoperability, and bounded fuzz runs. The [Miri workflow](.github/workflows/miri.yml) runs nightly. If a required job is skipped or fails, report it separately from successful jobs.

For a transport or storage change, check that the old and new CLI builds can exchange recordings and read each other's files. Build the two versions with the pinned toolchain. In the runner, pass both executables to the verifier:

```sh
python3 -B tests/interop/verify_mixed_revisions.py /path/to/reference/prism target/release/prism
```

See [how to repeat the bridge checks](docs/interop-compatibility.md#repeat-the-checks)
and [performance measurements](docs/performance.md) for timing commands.

### Test files and outputs

Use `$RUNNER_TEMP` for CI scratch data. For manual examples that produce files, use a fresh directory under `visual-test-out/` so the logs and recordings stay out of Git:

```sh
mkdir -p visual-test-out
run_dir=$(mktemp -d "$PWD/visual-test-out/manual.XXXXXX")
```

`tools/visual-test.sh` creates its own directory there and prints the path. Use [the fixture guide](tests/fixtures/README.md) for inputs shared by tests.

## Commits

Use a focused Conventional Commit. Verify each published revision with the GitHub Actions run for that commit on `main`. [Publication rules](rules/project.md#git-publication-and-completion)

## Security

Use the private channels in the [security policy](SECURITY.md) for vulnerability reports.
