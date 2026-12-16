---
type: View
title: Conversation pane
description: The selected session's recent turns, read from the files each tool already writes.
resource: https://github.com/snrsw/agnt/blob/main/src/transcript.rs
tags: [ui]
generated: { by: claude-opus-5-5, at: 2026-12-15T00:00:00Z }
sources:
  - id: transcript-rs
    resource: https://github.com/snrsw/agnt/blob/main/src/transcript.rs
    title: src/transcript.rs
  - id: markdown-rs
    resource: https://github.com/snrsw/agnt/blob/main/src/ui/markdown.rs
    title: src/ui/markdown.rs
  - id: app-rs
    resource: https://github.com/snrsw/agnt/blob/main/src/app.rs
    title: src/app.rs
  - id: adr-0001
    resource: https://github.com/snrsw/agnt/blob/main/docs/adr/0001-architecture.md
    title: "ADR-0001, D7"
---

# What it shows

Beside the list, the pane shows the last 40 user and assistant turns of the selected [session](/model/session.md). It is read-only; to reply, [attach or resume](/operations/attach-and-resume.md).

The turns are read when the session is selected. They are read again after a refresh of the list when they may have grown: the session is working, its state changed since the last read (the turn it wrote on finishing or on starting to wait for you), or the refresh was asked for, by `Ctrl+R` or on return from an attached CLI. The timer's refreshes leave a waiting or idle session's file alone. One read of a session runs at a time, and a re-read that fails keeps the turns already shown.[^app-rs]

# Scrolling

The pane opens at the newest turn. The mouse wheel over it scrolls the pane only, never the session list; anywhere else the wheel moves the selection.[^app-rs]

* While scrolled back, the pane shows `↓ newer below` and its turns are not read again, so the text does not move under the reader.
* It returns to the newest turn and catches up when the user scrolls to the bottom, selects another session, or asks for a refresh (`Ctrl+R`, or coming back from an attached CLI).

# How a turn is drawn

Each turn is rendered as markdown, not shown as raw text.[^markdown-rs]

* Bold, italic, strikethrough and inline code are styled, and their markers are hidden.
* Headings are bold, lists get `•` or numbers, quotes get a `│` bar, and code blocks are indented.
* A line break in the source is kept, so plain text keeps the lines it was written with.
* Tables are laid out in columns that fit the pane. A column too wide to fit is cut with `…`.

# Where the text comes from

agnt reads the files each tool already writes. It does not copy them.[^transcript-rs]

| Provider | File |
|---|---|
| [Claude Code](/providers/claude-code.md) | `~/.claude/projects/<cwd slug>/<session id>.jsonl` |
| [Codex](/providers/codex.md) | Rollout files under `~/.codex/sessions` |

A session that moved into a worktree keeps its file under another project directory, so every directory is searched for the session ID.

# Tolerant parsing

* Only user and assistant text is kept. Messages the tools inject on the user's side (command wrappers, reminders, environment blocks) are dropped.
* An unknown record is skipped, so a newer file format gives fewer turns instead of an error.
* Reading is done in the background; reading a whole conversation is limited to this pane, never the list.[^adr-0001]

[^transcript-rs]: src/transcript.rs
[^markdown-rs]: src/ui/markdown.rs
[^adr-0001]: ADR-0001, D7
[^app-rs]: src/app.rs
