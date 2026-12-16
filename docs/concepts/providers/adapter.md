---
type: Interface
title: Adapter
description: The one interface every provider implements, so the core and TUI never see tool-specific behaviour.
resource: https://github.com/snrsw/agnt/blob/main/src/providers/mod.rs
tags: [providers, architecture]
generated: { by: claude-opus-5-5, at: 2026-12-16T00:00:00Z }
sources:
  - id: providers-mod
    resource: https://github.com/snrsw/agnt/blob/main/src/providers/mod.rs
    title: src/providers/mod.rs
  - id: adr-0001
    resource: https://github.com/snrsw/agnt/blob/main/docs/adr/0001-architecture.md
    title: "ADR-0001, D3"
---

# Role

The core and the TUI work only with the shared [Session](/model/session.md) model and the `Adapter` trait. **Every tool-specific quirk stays inside one adapter module**, so a change in Claude Code or Codex touches one file.[^adr-0001] Both adapters are compiled into the binary; there is no plugin mechanism.

# Operations

| Method | Purpose |
|---|---|
| `capabilities` | Which operations work on this machine, and why not; see [Capabilities](/providers/capabilities.md) |
| `discover` | List sessions, with a note on what the listing covers |
| `observe` | Refresh [runtime state](/model/runtime-state.md) for given keys; a key left out has no state the provider can assert. A full refresh does not call it, because `discover` already returns each session's state. Supporting it puts a provider on the list's refresh timer ([Views](/ui/views.md)), which re-runs `discover` unless the adapter asks to be polled with `observe` (Codex, whose discovery rereads history files) |
| `preview` | A short excerpt for the row |
| `conversation` | Recent turns for the [conversation pane](/ui/conversation-pane.md) |
| `start` | Begin a new session; see [Start](/operations/start.md) |
| `attach`, `resume` | Return a command to hand the terminal to; see [Attach and resume](/operations/attach-and-resume.md) |
| `reply` | Send text into the session without taking the terminal; returns `Sent` or `Confirm` when it must change the session first and the user has to agree; see [Reply from the list](/operations/reply.md) |
| `stop` | End the execution; returns Confirmed, Requested, Interrupted, or NothingRunning |
| `delete` | Remove the session through the provider's CLI; see [Hide and delete](/operations/hide-and-delete.md) |

# Differences are typed, not hidden

Where the tools differ, the return type says so instead of pretending they are alike.[^providers-mod]

* `start` returns either a started session with its identity (Claude) or a terminal hand-off after which the new session is discovered (Codex). Inventing an identity for a session that does not exist yet would be wrong.
* `stop` returns `Confirmed` when the provider confirms the end, `Requested` when the end must be observed later, `Interrupted` when only the current turn was stopped and the session stays open (Codex), or `NothingRunning` when there was nothing to stop.
* `reply` returns `Confirm { question }` instead of acting when sending needs something the user must agree to first, such as stopping an idle Claude job. The call is repeated with `confirmed` set once they do.
* A hand-off is an argument array plus a working directory and a note, never a shell string.

[^providers-mod]: src/providers/mod.rs
[^adr-0001]: ADR-0001, D3
