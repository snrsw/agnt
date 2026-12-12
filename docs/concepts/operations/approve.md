---
type: Operation
title: Approve from the list
description: Answering a session's permission prompt from agnt's list, through the tools' own PermissionRequest hook that `agnt hook install` adds, without attaching.
resource: https://github.com/snrsw/agnt/blob/main/src/approval.rs
tags: [operations, hooks, security]
generated: { by: claude-opus-5-5, at: 2026-12-11T00:00:00Z }
sources:
  - id: approval-rs
    resource: https://github.com/snrsw/agnt/blob/main/src/approval.rs
    title: src/approval.rs
  - id: app-rs
    resource: https://github.com/snrsw/agnt/blob/main/src/app.rs
    title: src/app.rs
  - id: hook-setup-rs
    resource: https://github.com/snrsw/agnt/blob/main/src/hook_setup.rs
    title: src/hook_setup.rs
  - id: claude-hooks
    resource: https://code.claude.com/docs/en/hooks.md
    title: "Claude Code hooks: PermissionRequest"
  - id: codex-hooks
    resource: https://learn.chatgpt.com/docs/hooks.md
    title: "Codex hooks: PermissionRequest"
---

# What it is

Claude Code and Codex both run a `PermissionRequest` hook just before they ask the user to approve a tool call. A hook can answer allow or deny, or print nothing, in which case the tool shows its own dialog.[^claude-hooks][^codex-hooks] `agnt hook permission claude` and `agnt hook permission codex` are that hook. Codex also asks the user to trust a new hook once, in `/hooks`.[^codex-hooks]

# Installing the hook

**`agnt hook install` adds the hook to the user's own settings for each tool on the machine** (`settings.json` in Claude Code's config directory, `hooks.json` in Codex's), or for the tools named. Nothing happens to those files until the user runs it.

- **Only agnt's entry changes.** Other keys and hooks, their order, the indentation, final newline and permissions stay; numbers and inline arrays come back in JSON's usual form, and a key written twice keeps its last value, as the tools read it. A link is changed where it points; a link to nothing, something other than a regular file (a link to `/dev/null`, say), a read-only file, a file that is not JSON and a `hooks` not shaped as the tool documents are left alone, with the lines to add by hand printed where it can.
- **It adds the hook once.** A line that starts with agnt's hook, under any path to agnt and with anything after it, counts as installed, and nothing already there is changed. When such a line names an absolute path to an agnt that is gone (a cleaned build directory, say), `agnt hook install` fails and `agnt doctor` reports it, each saying how to replace it; a path the shell expands (`$HOME/...`) is not judged.
- **The hook line** gives the full path when this binary is a file named `agnt` that is not the `agnt` on `PATH`, so the hook runs the agnt that installed it, and when an entry ahead of agnt's in `PATH` is relative (`.`, or an empty one, which would find a file in the project the tool runs in) or one others can write, through which plain `agnt` could find another file first. Otherwise it says plain `agnt`, so upgrades keep working, and a wrapper script named `agnt` (as some packages install) works too, as long as agnt is on the `PATH` the tool runs with. It is worked out only when there is something to write.
- **Who can change what the hook runs.** The tool runs that path on every permission prompt, so, whichever the line names, **the install is refused if any file, link or directory on the way to the binary is another user's, or can be changed by other users or the user's group**, and the message names it. For plain `agnt` the way starts where `PATH` finds it, and each link is followed a step at a time. A sticky directory anyone may write (`/tmp`) counts as changeable, since once the file is gone anyone may put one there; one only root and a group may write (the Nix store) does not. Run as root on another user's settings (as with `sudo`), install and uninstall refuse, since the file would become root's.
- **Codex.** A line in `config.toml`, not commented out, that mentions `agnt hook permission codex` counts as installed; agnt does not edit that file. agnt does not trust the hook in Codex for the user: the review in `/hooks` stays the user's step.[^hook-setup-rs][^codex-hooks]

`agnt hook uninstall` takes out agnt's own lines, and any list or object that left empty; a line with more on it, and a hook in Codex's `config.toml`, are left to the user, and uninstall then fails, naming where the hook still runs. `agnt doctor` shows where the hook is installed for each tool, and says so when it runs an agnt that is gone. Only `agnt hook permission` is run by a tool, so only a mistake in it, with the request on its standard input, stays silent. Any other `agnt hook` line run that way fails with exit 1, which the tools show without denying the request (2 would deny it in Claude Code); typed at a terminal, a mistake fails as any other does.

# How a request travels

1. The tool runs the hook with the request on stdin: the session ID, the tool name and its input.
2. The hook connects to `approvals.sock` in agnt's data directory. **No list running means no socket, and the hook exits at once with no output: the tool asks as if no hook were installed.**[^approval-rs]
3. Connecting, sending the request and hearing back are bounded together. The list's event loop takes the request only while agnt has the terminal's focus and the session is on the list, and then answers `held`. **A list that does not say so within 2 seconds, because it is suspended, stuck or busy, is not waited on**: the hook gives up and the tool asks itself.[^approval-rs][^app-rs]
4. The session's row reads `Needs approval` with the tool and what it would do, and agnt rings the terminal like any [wait on the user](/ui/views.md). Since requests are held only while agnt has focus, this is mostly the bell in front of the user; a request that arrives while they are elsewhere goes to the session's own prompt, and the list's usual "needs you" notice follows its next refresh. The notification names the tool only, not the command, since it is seen and kept outside the terminal.[^app-rs]
5. The user answers; the hook prints the decision as the tool expects it and exits.

A request is held only for a session the list shows: one agnt knows and has not hidden. Any other is passed straight back. A session started in the [shell behind the prompt](/ui/prompt.md) is on screen there, so its hook passes at once: agnt marks that shell with `AGNT_IN_LIST_SHELL`, which anything started from it inherits. A long-lived process first started there, such as a tmux server or a tool's background service, passes it on to every session it starts later, and their requests are then never held. Which tools only the session can answer is each provider module's to say: for Claude Code, `AskUserQuestion` and `ExitPlanMode`, whose approval needs the user's reply along with it; none is known for Codex.[^approval-rs]

This is not an adapter operation and not in a provider's [capabilities](/providers/capabilities.md): agnt calls no CLI here, the tool calls agnt, and it works only where the user installed the hook.

# Answering

Enter on a row that asks opens the request: the command line by line, then every other field of the input as `name: value` (a `description` in text is shown last as a note; any other `description` is a field like the rest), with text such as an edit's old and new strings line by line, and each entry of a list or map (such as a MultiEdit's `edits`) on lines of its own, indented under its field. **Nothing in the request is left out**, since a field beside the command, like Claude's `dangerouslyDisableSandbox`, changes what allowing means. A command Codex sends as an argument vector is shown quoted as a shell would need it, so `["rm", "a b"]` does not read as two files.

| Key | Answer |
|---|---|
| `y` | Allow, only when the whole request is on screen |
| `n` | Deny. The session is told the user denied it from agnt |
| Enter | Answer in the session. A Claude session is [attached](/operations/attach-and-resume.md), where its own dialog appears. A Codex session shows the request again only to the client that owns the turn, so its dialog appears in its own terminal and the list says so, even when agnt could attach to it ([Codex](/providers/codex.md)) |
| Esc | Back to the list; the request keeps waiting for 30 s more, and the footer says so |

**Allowing has its own key rather than Enter**, unlike every other dialog: Enter is what opened it, and a held or doubled Enter must never run a command. A second Enter gives this request back and attaches, which is what Enter on the row did before. `y` and `n` do nothing for 0.3 s after the dialog opens, so keys typed for something else cannot answer it. `y` on a request that did not fit says so in the footer.[^app-rs]

**What was not read cannot be allowed.** A resize forgets what fit until the dialog is drawn again. Long lines are wrapped rather than cut, and a run of more than 16 blanks is written as a count, so nothing sits out of sight to the right. A request with more lines than the screen holds, or more than 500 lines or a line over 2,000 characters, shows as many as fit, says it can only be allowed in the session, and offers `n`, Enter and Esc. The same request on a taller terminal shows whole and can be allowed. When a session asks more than once, the dialog shows the first and says how many wait.[^app-rs]

# Giving the prompt back

A hook that is waiting hides the session's own dialog, so agnt gives every request back (no decision) whenever nobody is looking at the list: when the terminal reports that agnt lost focus (another window, tab or tmux pane, which may be the session's own; the footer then says the requests went back to be asked in the session), just before the terminal is handed to a session by attach, resume or an interactive start, and when agnt quits. Requests that arrive meanwhile are given back at once, by the listener, without reaching the list. **A request nobody opens goes back after 30 s**, and the footer says so; one whose dialog was closed with Esc gets another 30 s, so a list left on screen does not keep a session waiting until its hook times out; the one whose dialog is open stays. The row shows how long the request has waited. Coming back from a session counts as having the focus again. If the session stops waiting first (it was answered elsewhere, stopped, or its hook timed out), the hook hangs up and the row and any open dialog drop it, also when the list had not yet taken it.[^approval-rs]

An open dialog holds its request for 90 s, then gives it back too and says so, so a user who walked away leaves the session its own dialog rather than a timed-out hook. However often it is opened and closed, no request is held more than 120 s after it was asked, well within the hooks' default timeout of 600 s. A request given back while nobody was looking is news again: the next listing that says the session waits notifies as usual.

**Focus is only as good as the terminal's report.** In tmux with `focus-events` off, its default, agnt is never told the user turned away, so it takes no requests there and says so in the footer; a focus report arriving after all turns them on. Another terminal that does not report focus counts as always focused, so while agnt is open a session running in a terminal of its own waits for the list too, for up to 30 s unless its dialog is opened.[^claude-hooks][^codex-hooks]

# Safety

* **Only the same user.** The socket file is made readable and writable by its owner only as soon as it is bound, and each side checks the other's user ID before saying anything: the list ignores a hook run by another user, and the hook sends nothing to a list run by another user.[^approval-rs]
* **What is shown is what would run.** Control characters and characters that reorder, hide or imitate text (bidi overrides, zero-width, tag and variation characters, non-ASCII spaces) are written out as `<U+XXXX>`, a carriage return included, so a command cannot overwrite its own line.[^approval-rs] The list is written by hand, not taken from Unicode's properties, and look-alike letters from other scripts are shown as they are, as are right-to-left words in a terminal that reorders them.
* **One list answers.** A second agnt finds the socket taken, says so in the footer, and leaves the requests to the first for as long as it runs; started again after the first quits, it answers them. A list removes only the socket it made.
* **The user's own processes are trusted**, as they already are to edit the tools' settings: anything running as the user could post a request to the list, or listen in agnt's place while it is not running.
* **The hook and the list must agree on the data directory.** A hook run with a different `AGNT_DATA_DIR` finds no list and decides nothing.
* **A hook never denies by failing.** Whatever goes wrong in it exits 0 with no output, including a hook line agnt cannot read (a mistyped provider, or one written for a newer agnt) when its standard input is not a terminal, as it never is under a tool, since a failing hook shows an error in the session, and Claude Code denies the request when a `PermissionRequest` hook set to block on failure fails.[^cli-rs][^claude-hooks]
* Nothing is stored; a request lives in memory while its hook waits. A request larger than 1 MiB is left to the tool.

[^approval-rs]: src/approval.rs
[^app-rs]: src/app.rs
[^cli-rs]: src/cli.rs
[^hook-setup-rs]: src/hook_setup.rs
[^claude-hooks]: Claude Code hooks: PermissionRequest
[^codex-hooks]: Codex hooks: PermissionRequest
