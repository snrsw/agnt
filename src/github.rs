//! GitHub enrichment through an authenticated `gh`.
//!
//! Two things: the version `agnt doctor` reports, and the pull requests whose
//! head is a branch (snrsw/agnt#36), which become inferred link candidates.
//! The lookup is read-only (`gh pr list`), never prompts, and gives up after
//! `LOOKUP_TIMEOUT`, and answers with one pull request or none (`pick`).
//! When to ask, and never overwriting a manual link, are left to `inferred`
//! and the session view.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Deserialize;

use crate::model::{Link, LinkSource};
use crate::providers::AdapterError;
use crate::providers::process::{find_in_absolute_path, find_in_path, run_read_only_env, version_of};

pub const BINARY: &str = "gh";

/// How long one `gh pr list` may take, network included.
pub const LOOKUP_TIMEOUT: Duration = Duration::from_secs(10);

/// Enough to see an open pull request beside a branch's earlier ones; gh
/// lists the newest first.
const LOOKUP_LIMIT: &str = "10";

/// Set for each lookup: gh never prompts, nor checks for its own updates.
const LOOKUP_ENV: [(&str, &str); 2] = [("GH_PROMPT_DISABLED", "1"), ("GH_NO_UPDATE_NOTIFIER", "1")];

/// Dropped from agnt's own environment for each lookup. `GH_REPO` would point
/// gh at that repository instead of the session's directory. `GH_HOST` stays:
/// it names the GitHub Enterprise host the user signs in to.
const LOOKUP_DROP: [&str; 1] = ["GH_REPO"];

pub fn gh_binary() -> Option<PathBuf> {
    find_in_path(BINARY)
}

/// gh from an absolute `PATH` entry: it is run in a session's directory,
/// where a relative entry would be looked up.
pub fn gh_lookup_binary() -> Option<PathBuf> {
    find_in_absolute_path(BINARY)
}

pub async fn gh_version() -> Result<String, AdapterError> {
    version_of(gh_binary().as_deref(), BINARY).await
}

/// The pull request to suggest for `branch`, in the repository `gh`
/// resolves from `cwd`, as an inferred link whose evidence names the branch;
/// `None` when there is no clear answer (see `pick`). Pull requests of every
/// state are asked for, so a merged one on a branch still checked out can be
/// suggested. Never writes to GitHub and never prompts; any failure (no gh,
/// not signed in, offline, not a GitHub repository, timeout) is an `Err`.
///
/// `--head` matches the branch name only, whatever the owner, so in a clone
/// of a fork the answer can be another owner's pull request. That is one
/// reason it is shown as a guess.
pub async fn pr_for_branch(cwd: &Path, branch: &str) -> Result<Option<Link>, AdapterError> {
    let gh = gh_lookup_binary().ok_or_else(|| AdapterError::CliMissing {
        binary: BINARY.to_string(),
    })?;
    let head = format!("--head={branch}");
    let args = [
        "pr",
        "list",
        &head,
        "--state",
        "all",
        "--limit",
        LOOKUP_LIMIT,
        "--json",
        "url,number,state",
    ];
    let out = run_read_only_env(&gh, &args, Some(cwd), LOOKUP_TIMEOUT, &LOOKUP_ENV, &LOOKUP_DROP).await?;
    let prs = parse_pr_list(&out.stdout)?;
    pick(&prs, branch)
}

#[derive(Debug, Deserialize)]
struct Pr {
    url: String,
    /// `OPEN`, `CLOSED` or `MERGED`.
    state: String,
}

impl Pr {
    fn is_open(&self) -> bool {
        self.state.eq_ignore_ascii_case("open")
    }
}

/// The pull requests in `gh pr list --json url,number,state` output.
fn parse_pr_list(json: &[u8]) -> Result<Vec<Pr>, AdapterError> {
    serde_json::from_slice(json).map_err(|e| invalid(format!("gh pr list: {e}")))
}

/// The one pull request a branch clearly belongs to: its only open one, or,
/// with none open, its only one at all. Several open, several finished and
/// none open, or none at all: no answer, rather than a pick. An open one
/// wins over finished ones, since a branch name reused after an old merge
/// belongs to the new work.
fn pick(prs: &[Pr], branch: &str) -> Result<Option<Link>, AdapterError> {
    let open: Vec<&Pr> = prs.iter().filter(|p| p.is_open()).collect();
    let chosen = match (open.as_slice(), prs) {
        ([one], _) => one,
        ([], [one]) => one,
        _ => return Ok(None),
    };
    let mut link = Link::from_url(&chosen.url, LinkSource::Inferred).map_err(|e| invalid(e.to_string()))?;
    link.evidence = Some(format!("branch {branch}"));
    Ok(Some(link))
}

fn invalid(e: String) -> AdapterError {
    AdapterError::Io(std::io::Error::new(std::io::ErrorKind::InvalidData, e))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::LinkKind;

    fn answer(json: &str) -> Option<Link> {
        pick(&parse_pr_list(json.as_bytes()).unwrap(), "feat/x").unwrap()
    }

    fn pr(n: u64, state: &str) -> String {
        format!(r#"{{"number":{n},"state":"{state}","url":"https://github.com/o/r/pull/{n}"}}"#)
    }

    fn list(prs: &[String]) -> String {
        format!("[{}]", prs.join(","))
    }

    #[test]
    fn a_lookup_asks_about_the_sessions_directory_not_gh_repo() {
        assert!(LOOKUP_DROP.contains(&"GH_REPO"));
        assert!(!LOOKUP_DROP.contains(&"GH_HOST"));
        assert!(LOOKUP_ENV.iter().all(|(k, _)| !k.starts_with("GH_REPO")));
    }

    #[test]
    fn no_pull_request_is_no_answer() {
        assert_eq!(answer("[]\n"), None);
    }

    #[test]
    fn one_pull_request_is_an_inferred_link_naming_the_branch() {
        let l = answer(&list(&[pr(12, "OPEN")])).unwrap();
        assert_eq!(l.kind, LinkKind::PullRequest);
        assert_eq!(l.number, Some(12));
        assert_eq!(l.repo.as_deref(), Some("o/r"));
        assert_eq!(l.source, LinkSource::Inferred);
        assert_eq!(l.evidence.as_deref(), Some("branch feat/x"));
    }

    #[test]
    fn an_open_pull_request_beats_finished_ones() {
        let l = answer(&list(&[pr(30, "OPEN"), pr(4, "MERGED"), pr(2, "CLOSED")])).unwrap();
        assert_eq!(l.number, Some(30));
    }

    #[test]
    fn a_single_finished_pull_request_with_none_open_is_the_answer() {
        assert_eq!(answer(&list(&[pr(4, "MERGED")])).unwrap().number, Some(4));
    }

    #[test]
    fn several_open_or_several_finished_are_no_answer() {
        assert_eq!(answer(&list(&[pr(30, "OPEN"), pr(31, "OPEN")])), None);
        assert_eq!(answer(&list(&[pr(4, "MERGED"), pr(2, "CLOSED")])), None);
    }

    #[test]
    fn malformed_output_is_an_error() {
        assert!(parse_pr_list(b"not json").is_err());
        assert!(parse_pr_list(br#"{"url":"https://github.com/o/r/pull/1","state":"OPEN"}"#).is_err());
        assert!(parse_pr_list(br#"[{"url":"https://github.com/o/r/pull/1"}]"#).is_err());
        let bad = parse_pr_list(br#"[{"url":"nope","number":1,"state":"OPEN"}]"#).unwrap();
        assert!(pick(&bad, "feat").is_err());
    }
}
