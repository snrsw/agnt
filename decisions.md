# Decisions

## DR: Deleting a session from agnt
- **Date**: 2026-10-17
- **Context**: agnt could only hide a row (`Ctrl+X`, `agnt hide`), which keeps the provider's data. A real delete was requested.
- **Decision**: Delete through each provider's official CLI (`claude rm`, `codex delete`), after a confirmation in agnt. Never pass the flags that override the provider's own refusals. Forget agnt's record of the session only after the provider confirms.
- **Update (2026-10-18)**: Delete then Enter is the whole gesture, also for a running session: the adapter stops it first (`claude stop`, then `claude rm`). The separate Ctrl+S stop step is removed.
- **Update (2026-12-10)**: Holding Backspace to clear the prompt could run on into the dialog, which then swallowed the next task, so its Enter deleted the session. Now the key opens the dialog only after resting 1.2 s since it last erased text, typing or pasting closes the dialog, and `agnt delete` needs an explicit `y` (no terminal and no `--yes` means no delete).
- **Rationale**: The provider owns the conversation data and its safety checks (for example, Claude refuses to drop a worktree with unpushed commits). agnt deleting files itself would bypass those checks and break when the storage layout changes.
