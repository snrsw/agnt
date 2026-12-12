//! GitHub enrichment through an authenticated `gh`.
//!
//! Two things: the version `agnt doctor` reports, and the pull requests whose
//! head is a branch (snrsw/agnt#36), which become inferred link candidates.
//! The lookup is read-only (`gh pr list`), never prompts, and gives up after
//! `LOOKUP_TIMEOUT`. Deciding what to do with its answer (one PR or none,
//! never overwriting a manual link) is left to `inferred` and the session
//! view.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Deserialize;

use crate::model::{Link, LinkSource};
use crate::providers::AdapterError;
use crate::providers::process::{find_in_absolute_path, find_in_path, run_read_only_env, version_of};

pub const BINARY: &str = "gh";

/// How long one `gh pr list` may take, network included.
pub const LOOKUP_TIMEOUT: Duration = Duration::from_secs(10);

/// More than one match is already an answer (refuse to pick), so a few will do.
const LOOKUP_LIMIT: &str = "3";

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

/// Pull requests, of any state, whose head branch is `branch`, in the
/// repository `gh` resolves from `cwd`. Each is an inferred link whose
/// evidence names the branch. Never writes to GitHub and never prompts; any
/// failure (no gh, not signed in, offline, not a GitHub repository, timeout)
/// is an `Err`.
pub async fn prs_for_branch(cwd: &Path, branch: &str) -> Result<Vec<Link>, AdapterError> {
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
        "url,number",
    ];
    let env = [("GH_PROMPT_DISABLED", "1"), ("GH_NO_UPDATE_NOTIFIER", "1")];
    let out = run_read_only_env(&gh, &args, Some(cwd), LOOKUP_TIMEOUT, &env).await?;
    parse_pr_list(&out.stdout, branch)
}

#[derive(Deserialize)]
struct Pr {
    url: String,
}

/// The links in `gh pr list --json url,number` output.
fn parse_pr_list(json: &[u8], branch: &str) -> Result<Vec<Link>, AdapterError> {
    let invalid = |e: String| AdapterError::Io(std::io::Error::new(std::io::ErrorKind::InvalidData, e));
    let prs: Vec<Pr> = serde_json::from_slice(json).map_err(|e| invalid(format!("gh pr list: {e}")))?;
    prs.into_iter()
        .map(|pr| {
            let mut link =
                Link::from_url(&pr.url, LinkSource::Inferred).map_err(|e| invalid(e.to_string()))?;
            link.evidence = Some(format!("branch {branch}"));
            Ok(link)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::LinkKind;

    #[test]
    fn no_pull_request_is_an_empty_list() {
        assert!(parse_pr_list(b"[]\n", "feat").unwrap().is_empty());
    }

    #[test]
    fn one_pull_request_is_an_inferred_link_naming_the_branch() {
        let out = br#"[{"number":12,"url":"https://github.com/o/r/pull/12"}]"#;
        let links = parse_pr_list(out, "feat/x").unwrap();
        assert_eq!(links.len(), 1);
        let l = &links[0];
        assert_eq!(l.kind, LinkKind::PullRequest);
        assert_eq!(l.number, Some(12));
        assert_eq!(l.repo.as_deref(), Some("o/r"));
        assert_eq!(l.source, LinkSource::Inferred);
        assert_eq!(l.evidence.as_deref(), Some("branch feat/x"));
    }

    #[test]
    fn several_pull_requests_are_all_returned() {
        let out = br#"[{"number":12,"url":"https://github.com/o/r/pull/12"},
                       {"number":9,"url":"https://github.com/o/r/pull/9"}]"#;
        assert_eq!(parse_pr_list(out, "feat").unwrap().len(), 2);
    }

    #[test]
    fn malformed_output_is_an_error() {
        assert!(parse_pr_list(b"not json", "feat").is_err());
        assert!(parse_pr_list(br#"{"url":"https://github.com/o/r/pull/1"}"#, "feat").is_err());
        assert!(parse_pr_list(br#"[{"url":"nope","number":1}]"#, "feat").is_err());
    }
}
