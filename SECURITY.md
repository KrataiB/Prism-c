# Security Policy

## Supported versions

Prism is pre-1.0; only the `main` branch receives security fixes.

| Version | Supported |
| :--- | :--- |
| main | ✅ |
| tagged releases | best effort |

## Automated checks

GitHub Actions runs zizmor on the workflow definitions and RustSec on
`Cargo.lock`, without uploading to GitHub Code Scanning. These checks do not
replace CodeQL source analysis. CodeQL runs on public repositories and on
eligible private repositories only after an administrator enables GitHub Code
Security and sets the `ENABLE_CODEQL` Actions variable to `true`. A private
personal-account repository cannot enable that service in place.

## Reporting a vulnerability

Do **not** open a public issue for a security problem.

Use GitHub's private reporting: **Security → Report a vulnerability** on
<https://github.com/KrataiB/Prism-c>, or email the maintainer listed in the
repository profile.

Please include:

- affected component (P1, P2.1, P3, transport, demo),
- a minimal reproducer or the exact input that triggers it,
- impact (crash, memory corruption, key leak, auth bypass, DoS),
- whether it was found with ASan/UBSan, fuzzing, or by inspection.

You can expect an acknowledgement within 7 days. We will coordinate a fix and a
disclosure date with you; credit is given in the release notes unless you ask
otherwise.

## Scope notes

- The wire protocol is specified in `prism-specification.md`; deviations between
  the spec and the implementation are also security-relevant.
- P1 alone is not a security boundary (spec 5.6). Reports about unauthenticated
  P1 traffic should demonstrate an impact beyond that documented limit.
- Please never submit real keys, pairing records, or captured private traffic.
  Redact them; the pairing format is in spec 8.2.
