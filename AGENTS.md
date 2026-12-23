# Working on Prism

- Work on `main`. Inspect the working tree first and preserve uncommitted work.
- Follow [CONTRIBUTING.md](CONTRIBUTING.md) for crate boundaries, safety and tests.
  Read declarations, callers and tests before changing behavior. For build or CI
  work, inspect the affected manifests, toolchain, scripts and workflows.
- Preserve public contracts, wire bytes, external identifiers and recording
  layouts. Check literal fixtures against the target revision, not just an
  archived specification. Keep real keys, pairing records and captures private.
- Run tests and verification only in GitHub Actions. Report the exact revision
  and any missing, skipped or failed checks. Do not infer hardware support.
- Ask before committing, pushing, publishing, sending external messages,
  enabling hooks or changing remote protections. Confirm published revisions
  on `main` and verify enforcement before reporting it as active.
