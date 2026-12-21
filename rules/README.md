# Shared agent rules

The authoritative policy is [project.md](project.md). Every agent should read
that file before working. [AGENTS.md](../AGENTS.md) is the common entry point.

## Compatibility

| Client | Repository entry point | Loading mode | Evidence |
| --- | --- | --- | --- |
| Codex | `AGENTS.md` | Native | [Documentation](https://developers.openai.com/codex/guides/agents-md) |
| OpenCode | `AGENTS.md` | Native | [Documentation](https://opencode.ai/docs/rules/) |
| Other file-reading agents | `AGENTS.md` and `rules/project.md` | Explicit attachment or startup instruction | See below |

No installed-client smoke test has been claimed for this compatibility table.
Client settings can disable project instructions.

## Other agents

Use the client's project-instruction mechanism or attach the files with:

```text
Read AGENTS.md and rules/project.md before working on this repository.
Follow the shared rules and load the task-specific documents they reference.
```

If a client cannot follow file references, attach the canonical `rules/project.md`
file directly. Refresh the attachment when the file changes; do not maintain an
independent copy of the policy.

## Updating rules

1. Change policy in `rules/project.md`.
2. Keep `AGENTS.md` as the common entry point and do not duplicate policy text.
3. Run repository checks after policy updates.

Instruction files are guidance; they are not a security sandbox or proof that
GitHub branch restrictions have been activated.
