---
type: Operation
title: Hide and delete
description: Hiding removes a row from agnt's list only; deleting removes the session for good through the provider's CLI.
tags: [operations, data]
generated: { by: claude-opus-5-5, at: 2026-10-18T00:00:00Z }
sources:
  - id: cli-rs
    resource: https://github.com/snrsw/agnt/blob/main/src/cli.rs
    title: src/cli.rs
  - id: decisions
    resource: https://github.com/snrsw/agnt/blob/main/decisions.md
    title: "DR: Deleting a session from agnt"
  - id: adr-0001
    resource: https://github.com/snrsw/agnt/blob/main/docs/adr/0001-architecture.md
    title: "ADR-0001, D6"
---

# Two separate operations

| | Hide | Delete |
|---|---|---|
| Gesture | `agnt hide` | `Delete` (or `Backspace`) on an empty prompt, then Enter; or `agnt delete` |
| Touches | agnt's `metadata.json` only | The provider's data |
| Running session | Keeps running, hidden | Claude: stopped first, then deleted. Codex: deleted without being interrupted |
| Undo | `agnt restore`; `Ctrl+O` shows hidden rows | None |

# Hide

Hiding is a command-line operation; the list has no key for it. To stop a running session first, use `agnt stop`.

Hiding stores a `hidden_at` marker on the session's metadata. **The marker keeps the row hidden after every refresh, and it never stops a process.**[^adr-0001]

# Delete

Delete runs the provider's own CLI after agnt asks for confirmation.[^decisions] In the list, the dialog takes Enter, and any typing closes it (see [Prompt](/ui/prompt.md)). `agnt delete` takes only `y` or `yes`; an empty answer or end of input cancels, and with no terminal on stdin it refuses (exit code 3) unless `--yes` is given.[^cli-rs]

* [Claude Code](/providers/claude-code.md): `claude stop` if the session is active, then `claude rm`.
* [Codex](/providers/codex.md): `codex delete`, with nothing stopped first. Codex's stop only interrupts a turn, and delete does not depend on the Codex daemon.

**agnt never passes flags that override the provider's own refusals.** For example, Claude refuses to remove a worktree with unpushed commits; agnt shows Claude's message and stops. agnt forgets its own record of the session only after the provider confirms the delete.

# Why agnt does not delete files itself

The provider owns the conversation data and its safety checks. Deleting files directly would skip those checks and break when the storage layout changes.[^decisions] See [Data ownership](/storage/data-ownership.md).

[^decisions]: "DR: Deleting a session from agnt"
[^adr-0001]: ADR-0001, D6
[^cli-rs]: src/cli.rs
