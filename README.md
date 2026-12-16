# agnt

**agnt is a TUI that lists your Claude Code and Codex sessions in one place and gets you back into them.**

Each row shows the session's task, runtime state, classification, working directory, and linked PR or issue. Type a task to start a new session from the same screen.

Status: **early, but it runs against the real CLIs.** Claude sessions can be listed, started, attached, resumed, and stopped. Codex sessions can be listed, started, resumed, and deleted; while the local Codex daemon runs a session, agnt also shows its state, attaches to it, and can interrupt its current turn.

## Build and run

The development environment is a Nix flake (`nix develop`, or `direnv allow`). Without Nix, use stable Rust 1.93 or newer.

```sh
cargo build
cargo test
cargo run -- doctor   # what works on this machine, and why not
cargo run -- list     # your sessions, as text (--json for JSON)
cargo run             # the TUI
```

To try it without touching your real data, set `AGNT_DATA_DIR` to a scratch directory. If you have no sessions yet, `cargo run --example seed_demo` fills the list with samples.

The prompt uses Nerd Font glyphs. Set `AGNT_STYLE=plain` if your font lacks them.

When a session starts waiting on you, agnt rings the terminal bell and asks for a desktop notification (OSC 9). Set `AGNT_NOTIFY=off` to turn that off.

## Usage

The prompt at the bottom is always live: type a task and press `Enter` to start a session. Actions are Ctrl chords; `?` on an empty prompt lists them all.

| Key | Action |
| --- | --- |
| type, `Enter` | Start a session with the typed task |
| type, `Ctrl+S` | Reply to the selected session with the typed text (see below) |
| `Shift+Enter` | New line in the task (`Alt+Enter` or `Ctrl+J` on terminals that can't report Shift+Enter) |
| `Enter` on an empty prompt | Attach to the selected session, or open its permission request (see below) |
| `↑` `↓`, mouse wheel | Move |
| Mouse wheel over the conversation | Scroll the conversation |
| Click | Select the session under the pointer |
| `←` `→`, `Home` / `End` (`Ctrl+A` / `Ctrl+E`) | Move the caret in the prompt |
| `Ctrl+W` / `Ctrl+U` | Delete the word before the caret / clear the prompt |
| `Tab` | Switch the agent (Claude / Codex) |
| `S-Tab` | Switch to your shell and back |
| `Ctrl+T` | Cycle view: status, repository, workflow |
| `Ctrl+F` | Search |
| `Ctrl+O` | Show everything folded away: stopped sessions, saved history, hidden rows |
| `Ctrl+R` | Refresh |
| `Delete` / `Backspace` on an empty prompt, then `Enter` | Delete the selected session for good |
| `Ctrl+C` | Clear the prompt; quit when it is empty |

In every dialog, `Enter` confirms and `Esc` backs out.

### Coming back from a session

`Enter` hands the terminal to the agent's own CLI until it exits. For a running Claude session that is `claude attach`, which runs inside Claude's agent view: **press `Ctrl+Z` to come back to agnt.** Leaving the session any other way (`←`, `/exit`) opens Claude's agent view instead; quit it to return. The session keeps running either way.

### Replying from the list

Type a reply and press `Ctrl+S` to send it to the selected session without leaving the list. Enter still starts a new session.

- **Claude:** a stopped session continues in the background with your message (`claude --bg --resume`). An idle background session is stopped first, after a dialog asks; commands it left running in the background stop with it. A session that is working, waiting on you, or open in another terminal is refused: attach to reply there.
- **Codex:** only while the Codex daemon runs the session. An idle one starts a new turn; a working one gets your text added to the turn in progress. One waiting on approval or input is refused.

A refused reply stays in the prompt, with the reason.

### Answering permission prompts from the list

With a hook installed, a session that asks for permission shows the request on its row (`Needs approval: Bash cargo test`). `Enter` opens it: `y` allows, `n` denies, `Enter` leaves it to the session (attaching to a Claude session; a Codex session asks again in its own terminal), `Esc` leaves it waiting. A request too long to show whole on your screen can only be allowed in the session. When agnt is not running or not answering, while you are attached to a session, and for sessions started in agnt's shell mode, the hook decides nothing and the tool shows its own dialog as usual.

To turn it on, run:

```sh
agnt hook install
```

It adds the hook to your user settings for Claude Code (`~/.claude/settings.json`) and Codex (`~/.codex/hooks.json`), whichever are on this machine (name one to pick it: `agnt hook install codex`; `CLAUDE_CONFIG_DIR` and `CODEX_HOME` are followed).

**Codex asks you to trust a new hook once: open `/hooks` in Codex and trust it.**

- **Your settings stay.** Other settings and hooks, key order and indentation are kept; the rest comes back in JSON's usual form (inline arrays spread over lines, numbers written plainly, a key written twice kept once, as the tools read it). A file it cannot read or write is left as it is, and it says why.
- **Once.** Run it again and nothing changes. A hook already there is never rewritten; if it names an agnt that is no longer there (a cleaned build directory, say), `agnt hook install` and `agnt doctor` tell you how to replace it.
- **The hook line** says plain `agnt`, so upgrades keep working, as long as the tools run with agnt on their PATH (one started from a desktop launcher may not have your shell's). Run an `agnt` that is not on your PATH, or have an entry ahead of it in PATH that is relative (such as `.`) or that others can write, and the line names the full path instead. Either way agnt, and every link on the way to it, must be somewhere only you can change: not `/tmp`, but the Nix store is fine.
- **`agnt hook uninstall`** takes the hook out again; a line you wrote with more on it stays, and it tells you so. **`agnt doctor`** shows where it is installed.

If a settings file is a link into a store agnt cannot write (home-manager, for instance), `agnt hook install` says so and prints the lines to add there yourself:

```json
{
  "hooks": {
    "PermissionRequest": [
      { "hooks": [{ "type": "command", "command": "agnt hook permission claude" }] }
    ]
  }
}
```

(`codex` in place of `claude` for Codex.)

agnt holds a request only while it has your terminal's focus, and gives it back to the session the moment you switch away, or after 30 s if you don't open it.

**agnt needs your terminal to report focus.** In tmux, set `focus-events on`: without it agnt takes no requests and says so. A terminal that never reports focus counts as always focused, so while agnt is open a session in another terminal waits up to 30 s for the list before showing its own dialog.

A request whose dialog you opened goes back after 90 s, and none is held longer than 120 s in all. If you set the hook's `timeout`, keep it above that (the default is 600 s), and don't set `onFailure` to block on this hook, since a failed or timed-out hook would then deny. Questions (`AskUserQuestion`) and plan approval (`ExitPlanMode`) always stay in the session. The hook finds agnt through its data directory, so set `AGNT_DATA_DIR` the same for both if you set it. Only the same user's agnt can answer: the socket is private and both ends check each other's user ID. The hook always exits 0 with no output, even on a `hook permission` line this agnt cannot read, so a typo or an older agnt never fails or denies a request; any other `agnt hook` line it does not know, run by a tool, exits 1, which the tools show as an error without denying.

### Shell mode

`S-Tab` puts your login shell, running on a pseudo-terminal, in the prompt box. Completion, aliases, history, and full-screen programs all work. The directory the shell ends in is where the next session starts. `S-Tab` returns to the task prompt with your text intact.

agnt opens the shell set with `chsh`, not `$SHELL`, because `nix develop` overrides `$SHELL`. Set `AGNT_SHELL` to choose another. `cargo run --example shell_timing` shows where your shell's startup time goes.

### Views

- **Status** groups sessions by state, so what needs you is at the top.
- **Repository** groups sessions by repository, one line each.
- **Workflow** groups sessions by your own classification.

Stopped sessions and saved history are folded away by default (`Ctrl+O` shows them). Codex history older than 30 days is not read.

## Current state

| Area | State |
| --- | --- |
| Claude | Discover, observe, start, attach, resume, reply, stop, delete |
| Codex | Discover, start, resume, delete. Observe, attach, reply, and stop through the Codex daemon (experimental App Server) for sessions it hosts; stop interrupts the current turn only. `--no-daemon` sessions stay Unknown |
| Git | Branch and uncommitted work of each live session's directory |
| GitHub | Suggests a live session's PR from its branch through an authenticated `gh` (read-only), shown as a guess (`PR #12?`); none when several open PRs (or several finished ones, none open) share the branch |

Claude support uses the official CLI (`claude agents --json`, `claude attach`, `--resume`, `--bg`). Codex has no scriptable listing, so agnt reads `~/.codex/sessions` read-only, and asks the Codex daemon (`~/.codex/app-server-control/app-server-control.sock`, never started by agnt) which of those sessions are running. Without a daemon, Codex rows show state Unknown. `agnt doctor` lists each unsupported operation and the reason.

Architecture decisions are in [docs/adr/0001-architecture.md](docs/adr/0001-architecture.md). The concepts behind agnt (sessions, the two kinds of state, providers, hide versus delete) are explained in [docs/concepts](docs/concepts/index.md), an [OKF](https://github.com/GoogleCloudPlatform/knowledge-catalog) bundle.

## Data

Files live in the OS data directory for `agnt`, or in `AGNT_DATA_DIR`.

| File | Contents |
| --- | --- |
| `config.toml` | Optional settings and CLI paths |
| `metadata.json` | Your titles, classifications, links, hidden markers |
| `metadata.lock` | Lock held during updates |
| `sessions-cache.json` | List snapshot; safe to delete |
| `approvals.sock` | Where the list takes permission requests while it runs; removed on exit |

agnt never copies conversation text. Outside this directory it writes only when you run `agnt hook install` or `uninstall`, and then only its own hook entry in the tools' settings. `hide` removes a row from the list without deleting anything. `delete` removes the session for good, through the provider's own CLI.
