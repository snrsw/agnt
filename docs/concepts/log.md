# Update Log

## 2026-12-13
* **Update**: [Claude Code](/providers/claude-code.md) now describes interactive sessions. Claude Code 2.1.337 lists them in `claude agents --json` without a job ID, and that one entry made agnt reject the whole Claude listing. They now show as rows (`busy` Running, `idle` Idle), and attach, stop, and delete are refused for them with a reason instead of resuming. Resume refuses one still running interactively.

## 2026-12-12
* **Update**: [Capabilities](/providers/capabilities.md) now lists `preview` as unsupported for Claude Code too, matching the adapter, as do the [Claude Code](/providers/claude-code.md) and [Codex](/providers/codex.md) operation tables, and says why: the transcripts are read for the [conversation pane](/ui/conversation-pane.md), not for a row excerpt. The reasons `agnt doctor` prints for it no longer ask for a transcript source that now exists.

## 2026-12-11
* **Update**: [Approve from the list](/operations/approve.md): `agnt hook install` adds the permission hook to Claude Code's and Codex's user settings, once, changing nothing already in the files, with `agnt doctor` saying how to replace a line whose agnt is gone; `agnt hook uninstall` takes agnt's own lines out, and `agnt doctor` shows where the hook is. It refuses a hook binary that others could swap, through any file, link or directory on the way to it (`/tmp` included, the Nix store allowed), root writing another user's file, and a file it cannot read or write. Codex's trust step in `/hooks` stays the user's. [Data ownership](/storage/data-ownership.md) names the tools' hook settings as the one place outside its data directory that agnt writes, on request only.
* **Creation**: [Approve from the list](/operations/approve.md): with `agnt hook permission <claude|codex>` added as the tools' `PermissionRequest` hook, a session's permission request shows on its row, and Enter opens it: `y` allows (only a request shown whole), `n` denies, Enter answers in the session. Without a running, focused, answering list, and for sessions in agnt's shell, the hook decides nothing. [Runtime state](/model/runtime-state.md) says a held request shows as `waiting_approval`, [Prompt](/ui/prompt.md) gives the new keys, [Views](/ui/views.md) the notification, and [Data ownership](/storage/data-ownership.md) names `approvals.sock`. The hook exits 0 with no output even on a hook line it cannot read, so it never fails where the tool can see it. A request nobody opens goes back to its session after 30 s, an open one after 90 s, and in tmux without `focus-events` the list takes none.

## 2026-12-10
* **Update**: [Views](/ui/views.md) now say agnt rings the terminal bell and asks for a desktop notification (OSC 9) when a session starts waiting on you, only for a change seen in this run and not for hidden sessions or the one just attached to. `AGNT_NOTIFY=off` turns it off.
* **Update**: Live rows now show their directory's branch and uncommitted work (`3 files +120 -8, 2 untracked`). [Session](/model/session.md) says how git is read: after each refresh of the list, at most every 15 s and less often for slow trees, in memory only, without touching the index or running the repository's programs, `?` when unknown. [Views](/ui/views.md) says where it shows (cards, and the footer in the repository view), and [Data ownership](/storage/data-ownership.md) that it is not stored.
* **Update**: [Views](/ui/views.md) now say the list refreshes itself: every 5 s while a session is working or waiting, every 30 s otherwise, for providers that can observe state, and keeps the cursor near a row that disappears. The [conversation pane](/ui/conversation-pane.md) rereads the selection after a refresh when it is working, its state changed, or the refresh was asked for, and keeps its turns if a reread fails. [Adapter](/providers/adapter.md): a refresh no longer calls `observe` after `discover`.
* **Update**: Deleting is harder to trigger by accident. [Prompt](/ui/prompt.md): `Backspace` / `Delete` on an empty prompt opens the delete dialog only after resting 1.2 s since it last erased text, so a held key does not run on into it, typing or pasting closes the dialog instead of being dropped, the dialog names the session by title, and the next row is selected after a delete. [Hide and delete](/operations/hide-and-delete.md): `agnt delete` needs `y`/`yes`, cancels on empty input or EOF, and refuses without a terminal unless `--yes` is given.
* **Update**: [Attach and resume](/operations/attach-and-resume.md) now runs resume in the session's own directory instead of agnt's, and names a directory that no longer exists instead of failing as if the CLI were missing.

## 2026-12-07
* **Update**: The `Ctrl+X` row menu is gone. `Delete` (or `Backspace`) on an empty prompt, then Enter, deletes the selected session. Hiding is CLI-only (`agnt hide` / `agnt restore`), and the list can no longer set the workflow state or add a link. Touches [Prompt](/ui/prompt.md), [Hide and delete](/operations/hide-and-delete.md), [Workflow state](/model/workflow-state.md), [Link](/model/link.md).
* **Update**: [Prompt](/ui/prompt.md) now says a click on a row selects that session and the mouse wheel moves the selection.
* **Update**: [Prompt](/ui/prompt.md) now says `Ctrl+C` clears the prompt and quits only when it is empty (in shell mode it goes to the shell), and that a paste is inserted whole instead of being read as keys.

## 2026-12-06
* **Update**: Simpler keys. `Ctrl+X` now opens a row menu (`h` hide/restore, `d` delete, `c` classify, `l` link) that replaces `Ctrl+X` hide, `Ctrl+G`, `Ctrl+L`, and `Delete`/`Backspace` on an empty prompt. `Ctrl+O` now shows hidden rows as well as history, replacing `Ctrl+Y`. Every dialog confirms with Enter and backs out with Esc. Touches [Hide and delete](/operations/hide-and-delete.md), [Workflow state](/model/workflow-state.md), [Link](/model/link.md), [Views](/ui/views.md), [Prompt](/ui/prompt.md).
* **Update**: [Conversation pane](/ui/conversation-pane.md) now renders each turn as markdown: emphasis, headings, lists, quotes and code are styled, and tables are laid out in columns cut to fit the pane.
* **Update**: [Prompt](/ui/prompt.md) now says Shift+Enter breaks the line in a task (Alt+Enter and Ctrl+J where the terminal cannot report Shift+Enter), and that agnt turns on the kitty keyboard protocol for it.

## 2026-12-05
* **Update**: [Prompt](/ui/prompt.md) now has a caret: `←` `→`, `Home` / `End` and `Ctrl+A` / `Ctrl+E` move it, and typing, `Backspace`, `Delete` and `Ctrl+W` act at it. `Delete` with text in the prompt edits the text instead of opening the delete dialog.

## 2026-12-02
* **Update**: [Attach and resume](/operations/attach-and-resume.md) now says Ctrl+Z is the way back to agnt from an attached Claude session, since leaving it any other way opens Claude's agent view, and that the hand-off note is printed on the normal screen.

## 2026-11-11
* **Update**: [Start](/operations/start.md) now says how a background start is confirmed: agnt refreshes right after it and keeps polling while a row is `Starting`.

## 2026-10-18
* **Creation**: Added the initial bundle: [agnt](/product/agnt.md), [Design principles](/product/design-principles.md), and the [model](/model/index.md), [providers](/providers/index.md), [operations](/operations/index.md), [UI](/ui/index.md), and [storage](/storage/index.md) concepts.
