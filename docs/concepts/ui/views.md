---
type: View
title: Views
description: Three ways to group the list - by runtime state, by repository, or by workflow state.
resource: https://github.com/snrsw/agnt/blob/main/src/model/state.rs
tags: [ui]
generated: { by: claude-opus-5-5, at: 2026-10-18T00:00:00Z }
sources:
  - id: app-rs
    resource: https://github.com/snrsw/agnt/blob/main/src/app.rs
    title: src/app.rs
  - id: state-rs
    resource: https://github.com/snrsw/agnt/blob/main/src/model/state.rs
    title: src/model/state.rs
---

`Ctrl+T` cycles the three views. Each view answers a different question.[^state-rs]

| View | Groups by | Row shape | Question it answers |
|---|---|---|---|
| Status (default) | [Runtime state](/model/runtime-state.md) | Two-line card | What needs me now? |
| Repository | Repository and worktree | One-line row | What was I doing in this repo? |
| Workflow | [Workflow state](/model/workflow-state.md) | Two-line card | Where is each piece of work in my process? |

# Row shapes

* A card puts the task on its own line, with its [links](/model/link.md) at the end, and the details under it: provider, state, repository and branch, the uncommitted work in the directory (`3 files +120 -8, 2 untracked`, nothing when clean, a `?` when git could not give the whole count; see [Session](/model/session.md)), and age.
* A compact row sits under a repository heading. The repository is already known, so the branch or worktree name tells rows apart. It has no room for the uncommitted work, so the footer shows it for the selected row.

# Order inside a group

Rows sort by the group's rank, then by most recent activity, then by [session key](/model/session-key.md) for a stable order.

# Keeping it current

**The list refreshes itself, so a session that starts waiting on you moves into "needs you" without `Ctrl+R`.**[^app-rs] It asks every 5 seconds while any shown session is working or waiting on you, and every 30 seconds otherwise; an idle session has finished its turn and does not change by itself. A row that a failed listing left unconfirmed counts by its last known state for a minute, so a failed poll does not slow the timer but a listing that keeps failing does. Only providers that can observe a session's state are asked on the timer. [Claude Code](/providers/claude-code.md) is listed again; [Codex](/providers/codex.md) is asked only for the state of the rows it already has, through its daemon, so the timer does not reread its history files and a new Codex session appears on a full refresh. The header says "refreshing" only for a refresh the user or an operation asked for, not for the timer's. When a refresh drops the selected row, the row below it is selected, or the one above at the end, so the cursor does not jump to the top. A listing taken before a delete finished does not bring the deleted row back.

**When a session starts waiting on you, agnt tells the terminal.**[^app-rs] It rings the bell, which a terminal or tmux shows as a badge, a sound, or a bounce, and asks for a desktop notification with OSC 9, naming the session (`agnt: Fix the auth handler needs you`) or how many started waiting at once. A [permission request held by agnt's hook](/operations/approve.md) is news even for a session already waiting, and its notice names the tool but not the command (`agnt: Fix the auth handler asks to use Bash`), since a notification is seen and kept outside the terminal. A notice is only for a change the list saw in this run: a session already waiting when agnt starts, a hidden one (even while `Ctrl+O` shows it), or one you just attached to does not ring, and a state nobody could read changes nothing. Notices come from the list's own refresh, so none arrive while you are attached to a session. tmux passes on the bell but drops OSC 9 unless passthrough is set up. `AGNT_NOTIFY=off` turns it off.

# What is folded away

History rows (stopped, or unknown and only in saved history; see [Origin](/model/origin.md)) are folded away, and hidden rows are left out. `Ctrl+O` shows both, and pressing it again folds them away again. `Ctrl+F` searches titles, paths, IDs, and links.

[^app-rs]: src/app.rs
[^state-rs]: src/model/state.rs
