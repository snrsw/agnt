---
type: Operation
title: Reply from the list
description: Sending the prompt's text into the selected session with Ctrl+S, through each provider's own way of continuing it, without taking the terminal.
resource: https://github.com/snrsw/agnt/blob/main/src/app.rs
tags: [operations]
generated: { by: claude-opus-5-5, at: 2026-12-16T00:00:00Z }
sources:
  - id: app-rs
    resource: https://github.com/snrsw/agnt/blob/main/src/app.rs
    title: src/app.rs
  - id: claude-rs
    resource: https://github.com/snrsw/agnt/blob/main/src/providers/claude.rs
    title: src/providers/claude.rs
  - id: codex-rs
    resource: https://github.com/snrsw/agnt/blob/main/src/providers/codex.rs
    title: src/providers/codex.rs
  - id: codex-app-rs
    resource: https://github.com/snrsw/agnt/blob/main/src/providers/codex_app.rs
    title: src/providers/codex_app.rs
  - id: decisions
    resource: https://github.com/snrsw/agnt/blob/main/decisions.md
    title: "decisions.md, DR: Replying from the list"
---

# The gesture

Type in the [prompt](/ui/prompt.md), then press `Ctrl+S`: the text goes to the selected session instead of starting a new one. Enter still starts a new session.[^app-rs]

* The footer says `replying to …` while the provider is asked, off the event loop, then what came of it.
* **Sent:** the prompt is cleared, the list refreshes, and the [conversation pane](/ui/conversation-pane.md) reads the session again.
* **Refused or failed:** a message says why, and the text stays in the prompt.
* One reply is on its way at a time, so a second `Ctrl+S` cannot send the text twice.

# What each provider does

agnt uses only the provider's own way of continuing a session, and refuses where that could run the session twice or talk over a request it waits on.[^decisions]

| Session state | [Claude Code](/providers/claude-code.md) | [Codex](/providers/codex.md) |
|---|---|---|
| Stopped | `claude --bg --resume <uuid> <text>` in the session's directory; it continues in the background under the same ID | Refused unless the Codex daemon has the thread loaded |
| Idle | A background job is stopped (`claude stop`), then continued as above, after a dialog says so. Commands it left running in the background stop with it | `turn/start` through the daemon |
| Working | Refused: attach to send a message mid-turn | `turn/steer` adds the text to the turn in progress |
| Waiting on approval or input | Refused: attach to answer | Refused: answer its request first |
| Open interactively in a terminal | Refused: reply there | — |

Details per provider:

* **Claude** takes no message from outside an open session. `--bg --resume` on a session that is still open starts a copy under another ID, so agnt continues only a session the active listing no longer shows, and waits up to 5 s for a stopped one to leave it. If Claude does not list the session afterwards, the footer says the reply may have gone to a copy.[^claude-rs] A reply starting with `-` is refused, because `claude` would read it as an option.
* **Codex** replies go through the daemon only. A thread the daemon has not loaded may be running in a `--no-daemon` terminal, where `codex exec resume` would run it a second time, so it is refused.[^codex-rs][^codex-app-rs]

[^app-rs]: src/app.rs
[^claude-rs]: src/providers/claude.rs
[^codex-rs]: src/providers/codex.rs
[^codex-app-rs]: src/providers/codex_app.rs
[^decisions]: decisions.md, DR: Replying from the list
