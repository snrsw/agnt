---
type: Integration
title: Claude Code
description: The provider with full support, driven through `claude agents --json`, `--bg`, `attach`, `stop`, and `rm`.
resource: https://github.com/snrsw/agnt/blob/main/src/providers/claude.rs
tags: [providers, claude]
generated: { by: claude-opus-5-5, at: 2026-12-16T00:00:00Z }
sources:
  - id: claude-rs
    resource: https://github.com/snrsw/agnt/blob/main/src/providers/claude.rs
    title: src/providers/claude.rs
  - id: adr-0001
    resource: https://github.com/snrsw/agnt/blob/main/docs/adr/0001-architecture.md
    title: "ADR-0001, D3 and D4"
---

# How agnt drives it

All operations go through the official `claude` CLI.[^claude-rs]

| Operation | Command |
|---|---|
| discover, observe | `claude agents --json` (and `--all` for finished ones) |
| start | `claude --bg <prompt>` in the chosen directory |
| attach | `claude attach <job id>` |
| resume | `claude --resume <conversation uuid>` |
| reply | `claude --bg --resume <conversation uuid> <text>` in the session's directory; an idle job is stopped first, after the user agrees; refused while it works, waits or is open in a terminal ([Reply from the list](/operations/reply.md)) |
| stop | `claude stop <job id>` |
| delete | `claude stop` if still listed as active, then `claude rm` |
| preview | Unsupported: `claude logs` returns the terminal screen, not the conversation |

# Two identifiers

**A background job ID and a conversation UUID are different things, and agnt keeps them apart.**[^adr-0001] The job ID is a runtime handle used by `attach` and `stop`. The UUID is the [session key](/model/session-key.md) used by `--resume`. Resuming restores a conversation; it does not mean the old process was kept.

# Interactive sessions

`claude agents --json` also lists sessions running interactively in their own terminal (`kind: "interactive"`). They have a conversation UUID but no job ID and no `state`, only the process `status`.[^claude-rs] agnt shows them as rows: `busy` is Running and `idle` is Idle while listed as active; any other status stays Unknown. With no job ID there is nothing for `claude attach`, `stop`, or `rm` to act on, so those are refused with the reason "switch to that terminal". agnt never resumes one instead, and `resume` itself refuses a session the active listing shows running interactively, since that would run the conversation twice. An entry with neither ID is skipped, and no entry can fail the whole listing.

# Execution model

Claude runs sessions in its own background service. agnt is a client: it starts, observes, and attaches, and work keeps running when you return to the list. The [conversation pane](/ui/conversation-pane.md) reads `~/.claude/projects/<cwd slug>/<session id>.jsonl`.

[^claude-rs]: src/providers/claude.rs
[^adr-0001]: ADR-0001, D3 and D4
