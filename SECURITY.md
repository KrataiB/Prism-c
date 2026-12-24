# Security policy

Security fixes go to `main`. Fixes for tagged releases are best-effort.

P1 strip transport is not a security boundary. Do not rely on P1 alone for
confidentiality or peer authentication.

## Reporting a vulnerability

Use **Report a vulnerability** on the [Security tab](https://github.com/KrataiB/Prism-c/security).
If unavailable, contact the [maintainer](https://github.com/KrataiB) privately.
Include the affected revision, component, steps using synthetic input, and impact.
Keep reports, keys, pairing records, and private captures out of public issues.

Expect acknowledgment within seven days. The maintainer coordinates disclosure
and credits reporters who request it. See the [CodeQL workflow](.github/workflows/codeql.yml)
for automated security checks.
