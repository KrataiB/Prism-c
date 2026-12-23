# Security policy

## Supported versions

Prism is pre-1.0. Security fixes go to `main`. Tagged releases receive fixes
on a best-effort basis. See the [release history](https://github.com/KrataiB/Prism-c/releases).

## Reporting a vulnerability

Contact the [maintainer](https://github.com/KrataiB) through a private channel.
If GitHub offers **Report a vulnerability** on the
[repository Security tab](https://github.com/KrataiB/Prism-c/security), you can
report it there. Keep vulnerability reports out of public issues.

Include the revision, affected command or component, steps to reproduce with synthetic input, and the observed impact. Keep identity files, private keys, pairing records, and private captures out of the report.

Expect an acknowledgment within seven days. The maintainer will coordinate the fix and disclosure date. Release notes credit reporters unless they request otherwise.

## Automated checks

The [Security checks workflow](.github/workflows/codeql.yml) audits GitHub Actions and Rust dependencies. CodeQL source analysis runs on public repositories and on eligible private repositories with Code Security and `ENABLE_CODEQL` enabled.

## Scope notes

The [protocol specification](prism-specification.md) defines the wire format
and security requirements. Use P1 framing alone only on a trusted link, as
described in [section 5.6](prism-specification.md#56-p1-security-scope).
