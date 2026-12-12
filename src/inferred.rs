//! Pull requests `gh` suggests for live sessions, from the branch git says
//! their directory is on.
//!
//! Held in memory only and never written anywhere: a guess is cheap to make
//! again and must not outlive the run that made it. The event loop does the
//! lookups after a listing; this keeps the answers and decides which sessions
//! are due. A session no longer live is forgotten.
//!
//! A suggestion is made only when exactly one pull request has the branch as
//! its head; several are a reason to pick none. Once a session has one it
//! keeps it, whatever branch the directory moves to later, so a checkout does
//! not silently re-link it. A lookup that found nothing, or failed, is tried
//! again for the same branch after `RETRY` at the soonest; `Ctrl+R` lets it
//! try at once.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use crate::model::{Link, SessionKey};
use crate::providers::AdapterError;

/// The shortest wait before a branch that gave no link is looked up again.
pub const RETRY: Duration = Duration::from_secs(10 * 60);

/// Branches never looked up: a default branch is where many unrelated pull
/// requests are merged into, not the head of one.
const DEFAULT_BRANCHES: [&str; 2] = ["main", "master"];

/// One lookup to make.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lookup {
    pub key: SessionKey,
    pub cwd: PathBuf,
    pub branch: String,
}

/// A live, listed session, as far as lookups go.
#[derive(Debug, Clone)]
pub struct Live {
    pub key: SessionKey,
    pub cwd: PathBuf,
    /// What git last said the directory is on; `None` when detached, outside
    /// a repository, or not read yet.
    pub branch: Option<String>,
}

#[derive(Debug, Default)]
pub struct InferredLinks {
    sessions: BTreeMap<SessionKey, Entry>,
}

#[derive(Debug)]
struct Entry {
    /// The branch last looked up.
    branch: String,
    /// The one pull request found; kept for good once set.
    link: Option<Link>,
    /// When the last lookup was offered; `None` looks up at the next chance.
    checked: Option<Instant>,
    looking: bool,
}

impl InferredLinks {
    /// Lookups to make now, given every live, listed session and whether
    /// `gh` is installed. They are marked as under way, so a slow one is
    /// never doubled.
    pub fn due(&mut self, live: impl IntoIterator<Item = Live>, gh: bool, now: Instant) -> Vec<Lookup> {
        let live: Vec<Live> = live.into_iter().collect();
        let keys: BTreeSet<&SessionKey> = live.iter().map(|l| &l.key).collect();
        self.sessions.retain(|k, _| keys.contains(k));
        if !gh {
            return Vec::new();
        }
        let mut due = Vec::new();
        for Live { key, cwd, branch } in live {
            let Some(branch) = branch.filter(|b| worth_looking_up(b)) else {
                continue;
            };
            if let Some(e) = self.sessions.get(&key)
                && (e.link.is_some()
                    || e.looking
                    || (e.branch == branch && e.checked.is_some_and(|at| now < at + RETRY)))
            {
                continue;
            }
            self.sessions.insert(
                key.clone(),
                Entry {
                    branch: branch.clone(),
                    link: None,
                    checked: Some(now),
                    looking: true,
                },
            );
            due.push(Lookup { key, cwd, branch });
        }
        due
    }

    /// Record what a lookup found. Exactly one pull request becomes the
    /// session's link; none, several, or an error leave it without one. A
    /// lookup for a session forgotten meanwhile is dropped.
    pub fn apply(&mut self, key: &SessionKey, branch: &str, found: Result<Vec<Link>, AdapterError>) {
        let Some(e) = self.sessions.get_mut(key) else {
            return;
        };
        if e.branch != branch {
            return;
        }
        e.looking = false;
        e.link = match found {
            Ok(mut links) if links.len() == 1 => links.pop(),
            _ => None,
        };
    }

    /// Let every session without a link be looked up again at once: on
    /// `Ctrl+R`. A link already found stays.
    pub fn expire(&mut self) {
        for e in self.sessions.values_mut() {
            e.checked = None;
        }
    }

    /// The pull request suggested for `key`.
    pub fn get(&self, key: &SessionKey) -> Option<&Link> {
        self.sessions.get(key)?.link.as_ref()
    }
}

fn worth_looking_up(branch: &str) -> bool {
    !branch.trim().is_empty() && !DEFAULT_BRANCHES.contains(&branch)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{LinkSource, Provider};

    fn key() -> SessionKey {
        SessionKey::new(Provider::Claude, "s1")
    }

    fn live(branch: Option<&str>) -> Live {
        Live {
            key: key(),
            cwd: PathBuf::from("/srv/proj"),
            branch: branch.map(str::to_string),
        }
    }

    fn pr(n: u64) -> Link {
        Link::from_url(&format!("https://github.com/o/r/pull/{n}"), LinkSource::Inferred).unwrap()
    }

    fn offline() -> AdapterError {
        AdapterError::Timeout {
            command: "gh pr list".into(),
            timeout_ms: 10_000,
        }
    }

    #[test]
    fn nothing_is_looked_up_without_gh_a_branch_or_on_a_default_branch() {
        let mut s = InferredLinks::default();
        let now = Instant::now();
        assert!(s.due([live(Some("feat"))], false, now).is_empty());
        assert!(s.due([live(None)], true, now).is_empty());
        assert!(s.due([live(Some(""))], true, now).is_empty());
        assert!(s.due([live(Some("main"))], true, now).is_empty());
        assert!(s.due([live(Some("master"))], true, now).is_empty());
        let due = s.due([live(Some("feat"))], true, now);
        assert_eq!(
            due,
            vec![Lookup {
                key: key(),
                cwd: PathBuf::from("/srv/proj"),
                branch: "feat".into()
            }]
        );
        // Under way: not doubled.
        assert!(s.due([live(Some("feat"))], true, now).is_empty());
    }

    #[test]
    fn one_pull_request_is_the_link() {
        let mut s = InferredLinks::default();
        s.due([live(Some("feat"))], true, Instant::now());
        s.apply(&key(), "feat", Ok(vec![pr(12)]));
        assert_eq!(s.get(&key()).and_then(|l| l.number), Some(12));
    }

    #[test]
    fn several_pull_requests_or_an_error_give_none() {
        let mut s = InferredLinks::default();
        let now = Instant::now();
        s.due([live(Some("feat"))], true, now);
        s.apply(&key(), "feat", Ok(vec![pr(1), pr(2)]));
        assert!(s.get(&key()).is_none());
        s.due([live(Some("feat"))], true, now + RETRY);
        s.apply(&key(), "feat", Err(offline()));
        assert!(s.get(&key()).is_none());
    }

    #[test]
    fn a_branch_with_no_link_waits_before_it_is_looked_up_again() {
        let mut s = InferredLinks::default();
        let now = Instant::now();
        s.due([live(Some("feat"))], true, now);
        s.apply(&key(), "feat", Err(offline()));
        assert!(s.due([live(Some("feat"))], true, now + RETRY / 2).is_empty());
        assert_eq!(s.due([live(Some("feat"))], true, now + RETRY).len(), 1);
        s.apply(&key(), "feat", Ok(vec![]));
        // Another branch is another question, asked at once.
        assert_eq!(s.due([live(Some("other"))], true, now + RETRY).len(), 1);
        s.apply(&key(), "other", Ok(vec![]));
        // Ctrl+R asks again at once.
        assert!(s.due([live(Some("other"))], true, now + RETRY).is_empty());
        s.expire();
        assert_eq!(s.due([live(Some("other"))], true, now + RETRY).len(), 1);
    }

    #[test]
    fn a_link_found_is_kept_across_a_branch_change() {
        let mut s = InferredLinks::default();
        let now = Instant::now();
        s.due([live(Some("feat"))], true, now);
        s.apply(&key(), "feat", Ok(vec![pr(12)]));
        s.expire();
        assert!(s.due([live(Some("other"))], true, now + RETRY * 2).is_empty());
        assert_eq!(s.get(&key()).and_then(|l| l.number), Some(12));
    }

    #[test]
    fn a_session_no_longer_live_is_forgotten() {
        let mut s = InferredLinks::default();
        let now = Instant::now();
        s.due([live(Some("feat"))], true, now);
        s.apply(&key(), "feat", Ok(vec![pr(12)]));
        s.due([], true, now);
        assert!(s.get(&key()).is_none());
        // A lookup still under way when it stopped being live is dropped.
        s.apply(&key(), "feat", Ok(vec![pr(12)]));
        assert!(s.get(&key()).is_none());
        // Forgotten even without gh.
        s.due([live(Some("feat"))], true, now);
        s.apply(&key(), "feat", Ok(vec![pr(12)]));
        s.due([], false, now);
        assert!(s.get(&key()).is_none());
    }
}
