# agnt

**agnt is a TUI that lists your Claude Code and Codex sessions in one place and gets you back into them.**

Each row shows the session's task, runtime state, classification, working directory, and linked PR or issue. Type a task to start a new session from the same screen.

Status: **early, but it runs against the real CLIs.** Claude sessions can be listed, started, attached, resumed, and stopped. Codex sessions can be listed, started, and resumed; attaching to a running Codex session is not supported yet.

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
| `Shift+Enter` | New line in the task (`Alt+Enter` or `Ctrl+J` on terminals that can't report Shift+Enter) |
| `Enter` on an empty prompt | Attach to the selected session |
| `↑` `↓`, mouse wheel | Move |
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
| Claude | Discover, observe, start, attach, resume, stop, delete |
| Codex | Discover, start, resume, delete; attach, observe, and stop need the Codex App Server |
| Git | Branch and uncommitted work of each live session's directory |
| GitHub | `gh` detection only |

Claude support uses the official CLI (`claude agents --json`, `claude attach`, `--resume`, `--bg`). Codex has no scriptable listing, so agnt reads `~/.codex/sessions` read-only; Codex rows show state Unknown. `agnt doctor` lists each unsupported operation and the reason.

Architecture decisions are in [docs/adr/0001-architecture.md](docs/adr/0001-architecture.md). The concepts behind agnt (sessions, the two kinds of state, providers, hide versus delete) are explained in [docs/concepts](docs/concepts/index.md), an [OKF](https://github.com/GoogleCloudPlatform/knowledge-catalog) bundle.

## Data

Files live in the OS data directory for `agnt`, or in `AGNT_DATA_DIR`.

| File | Contents |
| --- | --- |
| `config.toml` | Optional settings and CLI paths |
| `metadata.json` | Your titles, classifications, links, hidden markers |
| `metadata.lock` | Lock held during updates |
| `sessions-cache.json` | List snapshot; safe to delete |

agnt never copies conversation text. `hide` removes a row from the list without deleting anything. `delete` removes the session for good, through the provider's own CLI.
