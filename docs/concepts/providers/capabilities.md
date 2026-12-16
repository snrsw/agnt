---
type: Policy
title: Capabilities
description: Per-operation support with a reason, so an unsupported operation is never reported as success.
resource: https://github.com/snrsw/agnt/blob/main/src/model/capability.rs
tags: [providers]
generated: { by: claude-opus-5-5, at: 2026-12-16T00:00:00Z }
sources:
  - id: capability-rs
    resource: https://github.com/snrsw/agnt/blob/main/src/model/capability.rs
    title: src/model/capability.rs
  - id: readme
    resource: https://github.com/snrsw/agnt/blob/main/README.md
    title: README
  - id: claude-rs
    resource: https://github.com/snrsw/agnt/blob/main/src/providers/claude.rs
    title: src/providers/claude.rs
  - id: codex-rs
    resource: https://github.com/snrsw/agnt/blob/main/src/providers/codex.rs
    title: src/providers/codex.rs
---

# Rule

Each [adapter](/providers/adapter.md) reports, for each of nine operations, `Supported`, `SupportedAs { note }`, or `Unsupported { reason }`.[^capability-rs] `SupportedAs` is supported, with a note saying what the operation means for that provider when that is narrower than its name. **An unsupported operation fails with its reason; it is never reported as success.**

Operations: discover, observe, preview, start, attach, resume, reply, stop, delete.

# Where the reasons show

* `agnt doctor` lists every operation per provider with the reason it does not work, such as a missing CLI.[^readme]
* The TUI shows the reason when the user tries an unsupported action.
* When a CLI is missing entirely, every operation is unsupported with the same reason.
* `agnt doctor` prints a `SupportedAs` note next to "supported", for example `stop      supported (interrupts the current turn; the session stays open)` for Codex.

# Current support

| Operation | [Claude Code](/providers/claude-code.md) | [Codex](/providers/codex.md) |
|---|---|---|
| discover | Supported | Supported |
| observe | Supported | Supported, through the Codex daemon |
| preview | Unsupported | Unsupported |
| start | Supported | Supported |
| attach | Supported | Supported, while the Codex daemon has the thread loaded |
| resume | Supported | Supported |
| reply | Supported: continues a stopped or idle session in the background; refused while it works or waits | Supported, while the Codex daemon has the thread loaded |
| stop | Supported | Supported: interrupts the current turn only |
| delete | Supported | Supported |

Codex's observe, attach, and stop go through its daemon, which starts lazily and comes and goes. They are reported supported whenever `codex` is installed rather than probed once at startup, where the answer would go stale. Each call says what it found: with no daemon, rows stay Unknown and attach and stop fail with the reason.[^codex-rs] For Codex, **stop interrupts the turn in progress and does not end the session** ([Codex](/providers/codex.md)).

Neither provider supports `preview`, the short excerpt on a row. `claude logs` returns the terminal screen rather than the conversation, and the transcripts both tools write are read only for the [conversation pane](/ui/conversation-pane.md), not for a row excerpt.[^claude-rs][^codex-rs]

[^capability-rs]: src/model/capability.rs
[^readme]: README
[^claude-rs]: src/providers/claude.rs
[^codex-rs]: src/providers/codex.rs
