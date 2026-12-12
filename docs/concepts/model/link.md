---
type: Entity
title: Link
description: A PR, issue, or other URL attached to a session, ranked by where it came from.
resource: https://github.com/snrsw/agnt/blob/main/src/model/link.rs
tags: [model, github]
generated: { by: claude-opus-5-5, at: 2026-10-18T00:00:00Z }
sources:
  - id: link-rs
    resource: https://github.com/snrsw/agnt/blob/main/src/model/link.rs
    title: src/model/link.rs
  - id: session-rs
    resource: https://github.com/snrsw/agnt/blob/main/src/model/session.rs
    title: src/model/session.rs
  - id: github-rs
    resource: https://github.com/snrsw/agnt/blob/main/src/github.rs
    title: src/github.rs
  - id: inferred-rs
    resource: https://github.com/snrsw/agnt/blob/main/src/inferred.rs
    title: src/inferred.rs
---

# Kinds

A GitHub PR or issue URL becomes `PullRequest` or `Issue` with its repository and number; the list shows `PR #123` or `issue #98`. Any other http(s) URL becomes `Other`. An inferred link is labelled as a guess with a trailing `?`: `PR #12?`.[^link-rs]

# Sources and priority

| Source | Set by | Display priority |
|---|---|---|
| `manual` | The user, by editing `metadata.json` (the list has no key for it as of 2026-12-07) | 1 |
| `provider` | A field the provider reports | 2 |
| `inferred` | agnt, from the session's branch through `gh` (see below) | 3 |

**An inferred link never overwrites a manual one, and it is shown as a guess.** When two sources give the same GitHub PR or issue (however its URL is written, such as `/pull/12/files`), or the same URL for any other link, the higher-priority source wins, so a guess never appears beside a link the user or the provider already gave.[^session-rs]

Each link keeps the evidence it was attached from. A later HEAD change in the same directory therefore does not silently re-link the session. For an inferred link this holds only within one run of agnt: guesses are not stored, so a new run, or a session that comes back after stopping, being hidden, or dropping out of a listing, looks up its current branch again (see below).

Manual links are stored in `metadata.json`; observed links only in the cache. Inferred links are never stored. See [Session](/model/session.md).

# Inferred pull requests

The running list suggests a pull request for a live session from the branch git last saw its directory on:

| Rule | Behaviour |
|---|---|
| How | `gh pr list --head <branch> --state all` in the session's directory, through an authenticated `gh`. Read-only, never prompts, 10 s timeout. `GH_REPO` is dropped from agnt's environment for it, so the directory decides the repository; `GH_HOST` is kept. The evidence is `branch <name>`.[^github-rs] |
| When | After a listing or a read of the directory, for live, listed sessions on a branch other than `main` or `master`, and only when `gh` is installed. At most two lookups run at once, and drawing the list never waits on one.[^inferred-rs] |
| Which one | The branch's only open pull request; with none open, its only pull request of any state, so a merged one on a branch still checked out is suggested. An open one wins over earlier merged or closed ones that reused the branch name.[^github-rs] |
| No clear answer | **With several open pull requests, or several finished ones and none open, agnt picks none.** No pull request at all gives none too.[^github-rs] |
| Errors | A failure (`gh` missing or signed out, offline, not a GitHub repository, timeout) is silent and leaves the current guess as it was.[^inferred-rs] |
| Checking again | The same branch is asked again every 10 minutes at the soonest, or at once on `Ctrl+R`. The new answer replaces the guess, and no clear answer clears it.[^inferred-rs] |
| Branch changes | Within one run, a session that has a guess keeps it when its directory moves to another branch, and the new branch is not looked up. A session without one is asked about the new branch.[^inferred-rs] |
| Known limit | `--head` matches the branch name only, whatever the owner, so in a clone of a fork the guess can name another owner's pull request. That is one reason it is marked `?`.[^github-rs] |
| Storage | Memory only, per run of the TUI; `agnt list` never shows a guess. A session that stops being live and listed (stopped, hidden, left out of a listing) forgets its guess, and so does every session when agnt restarts. When it is live again, its current branch is looked up afresh, which may give a different pull request, still marked `?`.[^inferred-rs] |

[^link-rs]: src/model/link.rs
[^session-rs]: src/model/session.rs
[^github-rs]: src/github.rs
[^inferred-rs]: src/inferred.rs
