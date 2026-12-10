---
type: Entity
title: Session
description: One conversation with a coding agent, as agnt sees it - provider observation joined with user metadata.
resource: https://github.com/snrsw/agnt/blob/main/src/model/session.rs
tags: [model]
generated: { by: claude-opus-5-5, at: 2026-10-18T00:00:00Z }
sources:
  - id: session-rs
    resource: https://github.com/snrsw/agnt/blob/main/src/model/session.rs
    title: src/model/session.rs
  - id: git-rs
    resource: https://github.com/snrsw/agnt/blob/main/src/git.rs
    title: src/git.rs
  - id: workspace-rs
    resource: https://github.com/snrsw/agnt/blob/main/src/workspace.rs
    title: src/workspace.rs
---

# Definition

A session is one conversation in Claude Code or Codex. It is identified by its [session key](/model/session-key.md) and appears as one row in the list.

**Every session is built from two halves with different owners.**[^session-rs]

| Half | Type | Owner | Persisted in |
|---|---|---|---|
| Observation | `Session` | The provider | `sessions-cache.json` (regenerable) |
| Metadata | `SessionMeta` | The user | `metadata.json` (authoritative) |

`SessionView` joins the two for display and for `agnt list --json`. See [Data ownership](/storage/data-ownership.md) for the files.

# Observation fields

| Field | Meaning |
|---|---|
| `title`, `first_prompt`, `preview` | Text the provider reports about the task |
| `cwd` | Working directory the session runs in |
| `launch_git`, `observed_git` | Branch at launch and branch seen later |
| `runtime` | [Runtime state](/model/runtime-state.md), its evidence, and the time it was observed |
| `links` | [Links](/model/link.md) the provider reported or agnt inferred |
| `origin` | [Origin](/model/origin.md) |
| `last_activity_at` | Orders rows within a group |

# Metadata fields

| Field | Meaning |
|---|---|
| `title_override` | Title the user typed |
| `workflow` | [Workflow state](/model/workflow-state.md) |
| `hidden_at` | Set when the user [hides](/operations/hide-and-delete.md) the row |
| `links` | Links the user added; they win over observed ones |

# Derived values

* **Title**: the first non-empty of user override, provider title, an excerpt of the first prompt (60 characters), and the short ID.
* **Branch**: the launch-time branch wins, because a later HEAD change in a shared directory does not say which conversation moved.
* **Uncommitted work**: how many paths in the directory's whole work tree differ from HEAD (untracked ones included) and the lines added and removed in tracked files, such as `3 files +120 -8`. A clean tree shows nothing.
* **Repository and worktree**: derived from the path, not from git, so grouping needs no command per row. `<repo>/.claude/worktrees/<name>` and `<repo>/.worktrees/<name>` are recognised.
* **History row**: a Stopped session, or an Unknown one whose origin is History. These fold away by default (`Ctrl+O` shows them).

Both halves keep unknown JSON fields as they are, so a file written by a newer agnt survives an older one.

# What git says about the directory

The provider does not report what the agent has changed, so the TUI asks git for the branch and uncommitted work of each live, listed session's directory.[^workspace-rs] The answer is kept in memory apart from the session and joined in when a row is drawn: never cached, shared by every live session in the directory, and shown on no stopped, history, or hidden row. The count is on the card's second line; in the repository view it is on the footer for the selected session.

When it is read:

* After each refresh of the list (see [Views](/ui/views.md)), for every directory whose wait is over: at least 15 seconds, or ten times as long as its last read took, so git spends a tenth of the time on it at most. A count is about as old as that wait plus the list's own refresh interval.
* At the next refresh, for every directory, after `Ctrl+R` or a return from an attached session or a command run from the list.
* Until its first read lands, a directory's rows show no count, as do directories outside a work tree, or with no git installed.

What the count means:

* Files and lines: tracked paths `git status` lists as changed, and the lines `git diff HEAD` adds and removes in them over the whole tree. On a branch with no commit yet, the lines say `(lines ?)`.
* Untracked: new paths `git status` lists (a new directory is one, and none with `status.showUntrackedFiles=no`). They have no diff, so they are counted apart: `3 files +120 -8, 2 untracked`.
* A clean tree shows nothing. When git fails or times out, the branch already read stays and the row says `changes ?`, so a failed read never passes for a clean tree.

How it stays out of the way:[^git-rs]

* git never takes the index lock or rewrites the index, so an agent's own `git add` never fails because of agnt.
* No hook, fsmonitor (the built-in daemon included), external diff, or textconv program runs, and a partial clone does not fetch missing objects (`GIT_NO_LAZY_FETCH`; on an older git, `protocol.allow=never` unless the user's own `protocol.<name>.allow` permits it). Clean filters in the repository's config (Git LFS, say) still run, as for any `git status`.
* git is found in, and run with, only absolute `PATH` entries and the C locale, without `GIT_DIR`, `GIT_INDEX_FILE`, or the like from agnt's own environment.
* With the index never refreshed and fsmonitor off, a file whose timestamp changed but whose content did not is hashed again at each read, so a very large tree reads slower than a plain `git status`, and is read less often.

[^session-rs]: src/model/session.rs
[^git-rs]: src/git.rs
[^workspace-rs]: src/workspace.rs
