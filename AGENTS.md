# Agent instructions

Before planning, editing, reviewing, or running project commands, read
`rules/project.md` from the repository root and apply the shared project rules.
Read it in full even when another instruction file links here.

For protocol behavior, read the relevant clauses of `prism-specification.md`.
For an implementation change, inspect its public declarations, callers, and
tests first.
For tooling or build changes, inspect the root `Cargo.toml`, the crate
`Cargo.toml` files, `rust-toolchain.toml`, and the applicable files under
`tools/` and `.github/`.

`rules/project.md` is the authoritative policy. Tool-specific instruction files
are loaders, not independent policies. See `rules/README.md` for compatibility
and explicit loading instructions for other clients.
