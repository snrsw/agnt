---
type: Operation
title: Attach and resume
description: Handing the terminal to the official CLI for a live session (attach) or a saved conversation (resume), then taking it back.
resource: https://github.com/snrsw/agnt/blob/main/src/terminal.rs
tags: [operations, terminal]
generated: { by: claude-opus-5-5, at: 2026-12-02T00:00:00Z }
sources:
  - id: app-rs
    resource: https://github.com/snrsw/agnt/blob/main/src/app.rs
    title: src/app.rs
  - id: terminal-rs
    resource: https://github.com/snrsw/agnt/blob/main/src/terminal.rs
    title: src/terminal.rs
  - id: claude-rs
    resource: https://github.com/snrsw/agnt/blob/main/src/providers/claude.rs
    title: src/providers/claude.rs
  - id: codex-rs
    resource: https://github.com/snrsw/agnt/blob/main/src/providers/codex.rs
    title: src/providers/codex.rs
  - id: adr-0001
    resource: https://github.com/snrsw/agnt/blob/main/docs/adr/0001-architecture.md
    title: "ADR-0001, D4"
---

# Two different operations

| Operation | Target | Effect |
|---|---|---|
| Attach | A session that is running now | Joins the live execution |
| Resume | A saved conversation | Opens the conversation again in a new process |

**Resuming a conversation does not mean the old process was kept.**[^adr-0001] agnt says so in the note shown before hand-off.[^claude-rs]

Enter on an empty [prompt](/ui/prompt.md) picks the operation from the [runtime state](/model/runtime-state.md):

| State | Action |
|---|---|
| Live (starting, running, waiting, idle) | Attach |
| Stopped | Resume |
| Error or Unknown | agnt asks which one |

# Terminal hand-off

agnt does not draw the agent's screen itself. It hands the whole terminal to the official CLI:[^terminal-rs]

1. Ask the provider for the command off the event loop, so the list keeps drawing while it checks (Claude's listing, the Codex daemon). One attach or resume is prepared at a time; the hand-off starts when the answer arrives, and a refusal is shown as a message instead. **An open is dropped if the user moved on meanwhile**: pressed Esc, opened a dialog, confirmed deleting the row, switched to the shell, or started a session that took the terminal. The open is claimed when the key is pressed, so Esc or a confirmed delete typed right after Enter still drops it. The footer then says "not opened" and why, since the provider's answer is a check made earlier and acting on it later could, for Codex, run a thread twice.[^app-rs]
2. Leave the alternate screen and raw mode.
3. Pause agnt's keyboard reader so it does not steal the child's keystrokes.
4. Run the CLI's command as an argument array in the session's directory.
5. When the CLI exits, take the terminal back and redraw the list.

The note on how to come back is printed on the normal screen in step 2, because the list is no longer drawn after that.[^terminal-rs]

**Resume runs in the directory the session was recorded in, not where agnt was started.** [Claude Code](/providers/claude-code.md) files a conversation under its project directory, and the resumed agent's tools act in whatever directory it runs in. When agnt does not know the directory, resume runs where agnt does, as before. When the directory no longer exists, agnt says so and keeps the terminal.[^app-rs][^terminal-rs]

The terminal is restored even when the child fails to start or agnt panics.

# Coming back from an attached Claude session

`claude attach` runs inside Claude's own agent view, so how you leave decides where you land:[^claude-rs]

| Gesture | Lands in |
|---|---|
| Ctrl+Z (detach) | The agnt list |
| Left arrow or `/exit` | Claude's agent view; quitting it returns to the list |

The session keeps running either way.

# Attaching to a Codex session

[Codex](/providers/codex.md) attaches through `codex resume <id>`, which rejoins a thread the Codex daemon is running instead of running it again. agnt hands over only after the daemon confirms it has the thread loaded. Otherwise attach refuses with the reason and does not fall back to resume, since the conversation might be running in a `--no-daemon` terminal and would run twice.[^codex-rs] A Codex row the daemon reports live opens with attach on Enter, like any live row.

[^app-rs]: src/app.rs
[^terminal-rs]: src/terminal.rs
[^claude-rs]: src/providers/claude.rs
[^adr-0001]: ADR-0001, D4
[^codex-rs]: src/providers/codex.rs
