# Shared agent rules

The authoritative policy is [project.md](project.md). Every agent should read
that file before working. [AGENTS.md](../AGENTS.md) is the common entry point.
Client-specific files only load these two documents, so policy changes happen
in one place.

## Compatibility

Discovery formats were checked against the official documentation linked below
on 2026-12-19. This is documentation verification, not a claim that every client
was launched or that a model will obey every instruction.

| Client | Repository entry point | Loading mode | Evidence |
| --- | --- | --- | --- |
| Codex | `AGENTS.md` | Native | [Documentation](https://developers.openai.com/codex/guides/agents-md) |
| OpenCode | `AGENTS.md` | Native | [Documentation](https://opencode.ai/docs/rules/) |
| Claude Code | `CLAUDE.md` | Native `@` imports | [Documentation](https://code.claude.com/docs/en/memory) |
| Other file-reading agents | `AGENTS.md` and `rules/project.md` | Explicit attachment or startup instruction | See below |

No installed-client smoke test has been claimed for this compatibility table.
Automated repository checks validate the adapters and their targets, not model
behavior. Client settings can disable project instructions.

## Other agents

Use the client's project-instruction mechanism or attach the files with:

```text
Read AGENTS.md and rules/project.md before working on this repository.
Follow the shared rules and load the task-specific documents they reference.
```

If a client cannot follow file references, attach the canonical `rules/project.md`
file directly. Refresh the attachment when the file changes; do not maintain an
independent copy of the policy. An agent that cannot read or accept project
instructions cannot be made compatible merely by adding another filename.

## Updating rules

1. Change policy in `rules/project.md`.
2. Keep `AGENTS.md` as the common entry point and vendor files as short loaders.
3. For a new client, verify its discovery syntax and register its adapter in
   `tools/agent_rules.toml`.
4. Run repository checks and add a negative test if the adapter requires a new
   activation format.
5. Record documentation verification separately from an actual client run.

Repository checks enforce mechanical requirements regardless of the authoring
agent. Instruction files are guidance; they are not a security sandbox or proof
that GitHub branch restrictions have been activated.
