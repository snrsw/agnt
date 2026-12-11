# Decisions

## DR: Deleting a session from agnt
- **Date**: 2026-10-17
- **Context**: agnt could only hide a row (`Ctrl+X`, `agnt hide`), which keeps the provider's data. A real delete was requested.
- **Decision**: Delete through each provider's official CLI (`claude rm`, `codex delete`), after a confirmation in agnt. Never pass the flags that override the provider's own refusals. Forget agnt's record of the session only after the provider confirms.
- **Update (2026-10-18)**: Delete then Enter is the whole gesture, also for a running session: the adapter stops it first (`claude stop`, then `claude rm`). The separate Ctrl+S stop step is removed.
- **Update (2026-12-10)**: Holding Backspace to clear the prompt could run on into the dialog, which then swallowed the next task, so its Enter deleted the session. Now the key opens the dialog only after resting 1.2 s since it last erased text, typing or pasting closes the dialog, and `agnt delete` needs an explicit `y` (no terminal and no `--yes` means no delete).
- **Rationale**: The provider owns the conversation data and its safety checks (for example, Claude refuses to drop a worktree with unpushed commits). agnt deleting files itself would bypass those checks and break when the storage layout changes.

## DR: Answering permission prompts from the list
- **Date**: 2026-12-11
- **Context**: A session waiting for permission could only be answered by attaching to it. ADR-0001 deferred building approvals into agnt, because a conversation UI for them widens agnt's scope.
- **Decision**: Use the tools' own `PermissionRequest` hook. `agnt hook permission <claude|codex>` passes the request to the running list over a private Unix socket and prints the user's allow or deny; in every other case (no list, a list that does not take it within 2 s, a list without the terminal's focus or handed to a session, the session in agnt's shell, a question only the session can ask) it prints nothing and the tool shows its own dialog. A request too long to show whole can be denied but not allowed from the list. Installing the hook was left to the user (see the update below).
- **Update (2026-12-11)**: Copying the hook into each tool's settings by hand was the step that kept the feature from being used. `agnt hook install` now adds it to the user-level settings of Claude Code and Codex, and `agnt hook uninstall` takes it out. It runs only when asked, touches only its own entry (keeping the file's other content, order, indentation and permissions, writing through a link, never adding a second entry), and refuses a file it cannot read or that has another shape. It does not trust the hook in Codex for the user: that review stays in Codex's `/hooks`.
- **Rationale**: The hook is the documented, provider-owned way to answer a prompt, and printing nothing is its documented "no decision", so agnt adds no daemon and never asserts a state it did not see; the tool stays the authority. Answering what the user has not read whole would put agnt in charge of permissions it does not own. Adding the hook is a narrow, reversible edit the user asks for by name, and leaves the tool's own trust and settings in charge.
