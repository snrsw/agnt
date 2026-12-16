---
type: View
title: Prompt
description: The always-live input at the bottom - type a task to start, or switch to your real shell with Shift+Tab.
resource: https://github.com/snrsw/agnt/blob/main/src/shell.rs
tags: [ui, shell]
generated: { by: claude-opus-5-5, at: 2026-12-16T00:00:00Z }
sources:
  - id: readme
    resource: https://github.com/snrsw/agnt/blob/main/README.md
    title: README
  - id: shell-rs
    resource: https://github.com/snrsw/agnt/blob/main/src/shell.rs
    title: src/shell.rs
  - id: app-rs
    resource: https://github.com/snrsw/agnt/blob/main/src/app.rs
    title: src/app.rs
  - id: terminal-rs
    resource: https://github.com/snrsw/agnt/blob/main/src/terminal.rs
    title: src/terminal.rs
  - id: adr-0001
    resource: https://github.com/snrsw/agnt/blob/main/docs/adr/0001-architecture.md
    title: "ADR-0001, D4 amendment"
---

# Task mode

**The prompt is always live: there is no mode to enter before typing.**[^readme] Actions on the list use Ctrl chords, so typing never triggers one. Deleting the selected session is `Delete` on an empty prompt. Every dialog confirms with Enter and backs out with Esc, except a permission request, which allows with `y` so that a held Enter cannot run a command.

| Input | Result |
|---|---|
| Text, then Enter | [Start](/operations/start.md) a session with that task |
| Text, then `Ctrl+S` | [Reply](/operations/reply.md) to the selected session with that text instead[^app-rs] |
| `Shift+Enter` | Break the line; the task can span several lines[^app-rs] |
| Enter on an empty prompt | [Attach or resume](/operations/attach-and-resume.md) the selected session, or open its permission request when it [asks for one](/operations/approve.md) |
| `Tab` | Switch the agent between Claude and Codex |
| `←` `→`, `Home` / `End` (`Ctrl+A` / `Ctrl+E`) | Move the caret within the text; typing and deleting happen at the caret |
| `Backspace` / `Delete` with text | Delete the character before / under the caret |
| `Delete` or `Backspace` on an empty prompt, then Enter | [Delete](/operations/hide-and-delete.md) the selected session |
| `Ctrl+W` / `Ctrl+U` | Delete the word before the caret / clear the prompt |
| `Ctrl+C` | Clear the prompt; on an empty prompt, quit agnt[^app-rs] |
| Paste | Insert the pasted text at the caret, line breaks included; a paste never starts a session[^terminal-rs] |
| Click a row / mouse wheel | Select that session / move the selection up or down; over the [conversation pane](/ui/conversation-pane.md) the wheel scrolls the pane instead[^app-rs] |
| `?` on an empty prompt | List every key |

`↑` `↓` stay with the session list, so the caret moves only horizontally.[^readme] `Backspace` counts as Delete because it is the key labelled "delete" on a Mac. Either one opens a dialog first, and only after the key has rested for 1.2 seconds since it last erased text, which outlasts the usual delay before a held key starts repeating, so holding Backspace past the last character does not open it.[^app-rs] The dialog names the session by its title, agent, state and repository. Typing (including Shift+Enter, where the terminal can report it) or pasting closes it and goes to the prompt, so the Enter that ends a task never confirms a delete. After a delete the next row is selected, not the first.[^app-rs]

Telling Shift+Enter from Enter needs the kitty keyboard protocol, which agnt turns on when the terminal supports it and turns off before handing the terminal to an agent's CLI. Where the terminal cannot report it, `Alt+Enter` and `Ctrl+J` break the line instead.[^terminal-rs]

agnt also turns on bracketed paste, so a paste arrives as one piece of text rather than as keystrokes. In search and link fields a paste is joined into one line.[^terminal-rs] It turns on mouse capture too, for clicking rows; to select text on screen, hold `Shift` (`Option` in iTerm2 and Terminal.app) while dragging.[^terminal-rs]

# Shell mode

`Shift+Tab` puts the user's login shell, running on a pseudo-terminal, in the same box.[^shell-rs] Completion, aliases, history, and full-screen programs work, because the real shell (fish, zsh, bash) is doing them. `Shift+Tab` returns to task mode with the typed text kept. In shell mode `Ctrl+C` goes to the shell, and a paste reaches it the way a terminal sends one.[^app-rs]

**The directory the shell ends in is where the next session starts.** Shell mode exists to pick that directory without leaving agnt.

agnt opens the shell set with `chsh`, not `$SHELL`, because `nix develop` overrides `$SHELL`. `AGNT_SHELL` overrides both.[^readme]

# Why the shell is on a pty but agents are not

The ADR defers agnt owning the pty a provider's CLI runs on.[^adr-0001] That would mean keeping a hidden screen, reading output continuously, and keeping work alive after agnt exits. The shell has none of these needs: it is always visible, it is the user's own, and it should end with agnt. An earlier version that sent single lines to `$SHELL -c` was replaced because it had to reimplement what an interactive shell already does.

[^readme]: README
[^shell-rs]: src/shell.rs
[^app-rs]: src/app.rs
[^terminal-rs]: src/terminal.rs
[^adr-0001]: ADR-0001, D4 amendment
