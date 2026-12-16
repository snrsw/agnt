---
type: Integration
title: Codex
description: The provider read from saved history, with running state, attach, and turn interrupts through the local Codex daemon when it hosts the thread.
resource: https://github.com/snrsw/agnt/blob/main/src/providers/codex.rs
tags: [providers, codex]
generated: { by: claude-opus-5-5, at: 2026-12-16T00:00:00Z }
sources:
  - id: codex-rs
    resource: https://github.com/snrsw/agnt/blob/main/src/providers/codex.rs
    title: src/providers/codex.rs
  - id: codex-app-rs
    resource: https://github.com/snrsw/agnt/blob/main/src/providers/codex_app.rs
    title: src/providers/codex_app.rs
  - id: readme
    resource: https://github.com/snrsw/agnt/blob/main/README.md
    title: README
  - id: codex-transport
    resource: https://github.com/openai/codex/blob/rust-v0.174.0/codex-rs/app-server-transport/src/transport/unix_socket.rs
    title: Codex app-server control socket, rust-v0.174.0
---

# How agnt drives it

Codex has no scriptable session listing, so **agnt reads `~/.codex/sessions` read-only** to discover sessions.[^readme] History older than 30 days is not read.[^codex-rs] `CODEX_HOME` is followed.

Running state comes from somewhere else: the **Codex daemon**. Interactive `codex` runs its threads inside a shared local App Server unless it is started with `--no-daemon`. agnt connects to that server's control socket for observe, attach, and stop.[^codex-rs]

| Operation | How |
|---|---|
| discover | Read rollout files under `~/.codex/sessions`, then overlay the daemon's state on the rows it hosts |
| observe | Ask the daemon which threads it has loaded (`thread/loaded/list`) and read each one's status (`thread/read`) |
| start | Hand the terminal to `codex` with the prompt and directory; the new session is discovered afterwards |
| attach | Hand the terminal to `codex resume <id>`, only while the daemon has the thread loaded |
| resume | Hand the terminal to `codex resume <id>` |
| reply | `turn/start` on an idle thread, `turn/steer` on a running turn, only while the daemon has the thread loaded; refused while it waits on approval or input ([Reply from the list](/operations/reply.md)) |
| stop | **Interrupt the current turn** (`turn/interrupt`). The session stays open |
| delete | `codex delete --force <id>`, after agnt's own confirmation |
| preview | Unsupported |

`--force` only skips Codex's interactive prompt, which has no terminal to appear on; agnt has already asked the user.

# Reaching the daemon

The daemon listens on `$CODEX_HOME/app-server-control/app-server-control.sock`. On that socket it speaks WebSocket: an HTTP upgrade, then one JSON-RPC message per text frame, with no `"jsonrpc"` field.[^codex-transport] agnt opens one connection per call, checks the upgrade's `Sec-WebSocket-Accept` against a fresh random key, sends `initialize` with `experimentalApi: false`, and uses only stable-tier methods.[^codex-app-rs] **Each call has one 3-second deadline** covering connect, every request, and close, so a daemon that accepts but stalls costs the call at most that.

* **agnt never starts, stops, or restarts the daemon.** The daemon starts lazily and is often absent. A missing socket, or one nobody answers, means "no daemon": rows stay Unknown, and attach and stop say why they cannot act.
* A daemon whose `initialize` reports a different Codex home is treated as no daemon, so another home's threads are never shown.
* agnt never answers a request the daemon sends. Approval requests belong to the client that owns the turn.
* A daemon that does not know a method (`-32601`) or refuses `initialize` makes the call unsupported with that reason. Discovery still lists the history.

Codex labels the App Server experimental. Its protocol may change between Codex releases; agnt was checked against codex-cli 0.174.0.

# Running state

| Daemon status | [Runtime state](/model/runtime-state.md) |
|---|---|
| `idle` | Idle |
| `active`, no flags | Running |
| `active`, `waitingOnApproval` | WaitingApproval |
| `active`, `waitingOnUserInput` | WaitingInput (approval wins when both are set) |
| `systemError` | Error |
| not loaded, or `notLoaded` | No update: stays Unknown |

**A thread the daemon has not loaded is never reported as stopped.** A `codex --no-daemon` terminal may be running it, and agnt cannot see such a session at all. Codex unloads an idle thread about a minute after its last client leaves, so a loaded thread is one that is open somewhere or was just left.

The [refresh timer](/ui/views.md) polls Codex with `observe` alone and does not reread the history files. A row the daemon stops reporting goes back to Unknown.

# Attach is not resume

`codex resume <id>` rejoins a thread the daemon already runs instead of running it again. So attach first confirms the thread is loaded, then hands the terminal to `codex resume` in the thread's directory. **When the thread is not loaded, or there is no daemon, attach refuses instead of falling back to resume,** because the conversation might be running in a `--no-daemon` terminal and would then run twice. Resume stays available as its own choice.[^codex-rs]

Enter on a Codex permission request does not attach: Codex shows the request again only to the client that owns the turn, so it is answered in the terminal it runs in (see [Approve from the list](/operations/approve.md)).

# Stop interrupts the turn

Codex has no stable method to close a thread. **For Codex, stop interrupts the turn in progress and the session stays open** for the next one. agnt finds the turn with `thread/turns/list` (newest first), then sends `turn/interrupt` with the thread and turn ids.[^codex-app-rs]

* No turn running: nothing is interrupted, and stop says "nothing to interrupt" (`NothingRunning`).
* The daemon answers only once the turn has ended. When that takes longer than the call's deadline, stop reports the interrupt as requested.
* `agnt doctor` and `agnt stop --help` say that for Codex, stop interrupts the current turn and the session stays open.
* Thread not loaded, or no daemon: stop refuses with the reason.

Delete does not interrupt first and does not depend on the daemon; it calls `codex delete` either way.

[^codex-rs]: src/providers/codex.rs
[^codex-app-rs]: src/providers/codex_app.rs
[^readme]: README
[^codex-transport]: Codex app-server control socket, rust-v0.174.0
