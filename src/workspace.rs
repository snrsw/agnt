//! What git last said about the directories of live sessions.
//!
//! Held in memory only, beside the sessions, and joined into a row when it
//! is drawn: it describes a directory as it is now, so it is never cached and
//! a stopped row never shows it. The event loop does the reading, at each
//! listing refresh; this keeps the answers and decides which directories are
//! due.
//!
//! A directory waits at least `MIN_WAIT` between reads, or ten times as long
//! as its last read took if that is longer, so git spends a tenth of the
//! time on it at most, a slow or timed-out tree included. `Ctrl+R` reads them
//! all at once.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::model::{Changes, Workspace};
use crate::providers::AdapterError;

/// The shortest wait between two reads of a directory.
pub const MIN_WAIT: Duration = Duration::from_secs(15);

#[derive(Debug, Default)]
pub struct Workspaces {
    dirs: BTreeMap<PathBuf, Dir>,
}

#[derive(Debug, Default)]
struct Dir {
    /// `None` outside a repository, and until the first read lands.
    git: Option<Workspace>,
    /// When the last read was offered; `None` reads at the next listing.
    offered: Option<Instant>,
    /// How long after `offered` the next read is due.
    wait: Duration,
    reading: bool,
}

impl Workspaces {
    /// Directories to read at this tick, given every live, listed session's
    /// directory. They are marked as being read, so a slow read is never
    /// doubled. A directory no longer live is forgotten, so a session that
    /// comes back shows nothing stale.
    pub fn due(&mut self, live: impl IntoIterator<Item = PathBuf>, now: Instant) -> Vec<PathBuf> {
        let live: BTreeSet<PathBuf> = live.into_iter().collect();
        self.dirs.retain(|cwd, _| live.contains(cwd));
        let mut due = Vec::new();
        for cwd in live {
            let dir = self.dirs.entry(cwd.clone()).or_default();
            if dir.reading || dir.offered.is_some_and(|at| now < at + dir.wait) {
                continue;
            }
            dir.reading = true;
            dir.offered = Some(now);
            due.push(cwd);
        }
        due
    }

    /// Record a read of `cwd` that took `took`. When git could not answer
    /// (`Err`), the branch already read stays and the count is marked
    /// unknown, never dropped, which would read as a clean tree. A read of a
    /// directory forgotten meanwhile is dropped.
    pub fn apply_read(&mut self, cwd: &Path, read: Result<Option<Workspace>, AdapterError>, took: Duration) {
        let Some(dir) = self.dirs.get_mut(cwd) else {
            return;
        };
        dir.reading = false;
        dir.wait = MIN_WAIT.max(took.saturating_mul(10));
        dir.git = match read {
            Ok(git) => git,
            Err(_) => Some(Workspace {
                branch: dir.git.take().and_then(|w| w.branch),
                changes: Changes::Unread,
            }),
        };
    }

    /// Read every directory at the next listing: on `Ctrl+R`, and after a
    /// hand-off, during which the session may have changed or committed
    /// files.
    pub fn expire(&mut self) {
        for d in self.dirs.values_mut() {
            d.offered = None;
        }
    }

    /// What git last said about `cwd`.
    pub fn get(&self, cwd: &Path) -> Option<&Workspace> {
        self.dirs.get(cwd)?.git.as_ref()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FAST: Duration = Duration::from_millis(20);

    fn git(branch: &str, files: u32) -> Workspace {
        Workspace {
            branch: Some(branch.into()),
            changes: Changes::Counted {
                files,
                untracked: 0,
                lines: None,
            },
        }
    }

    fn timeout() -> AdapterError {
        AdapterError::Timeout {
            command: "git status".into(),
            timeout_ms: 3_000,
        }
    }

    fn cwd() -> PathBuf {
        PathBuf::from("/srv/proj")
    }

    #[test]
    fn a_directory_is_read_when_its_wait_is_over_but_never_twice_at_once() {
        let mut w = Workspaces::default();
        let now = Instant::now();
        assert_eq!(w.due([cwd(), cwd()], now), vec![cwd()]);
        // Still being read at the next tick: not read again.
        assert!(w.due([cwd()], now + MIN_WAIT).is_empty());
        w.apply_read(&cwd(), Ok(Some(git("feat", 1))), FAST);
        assert_eq!(w.due([cwd()], now + MIN_WAIT), vec![cwd()]);
    }

    #[test]
    fn a_slow_directory_is_read_less_often() {
        let mut w = Workspaces::default();
        let t0 = Instant::now();
        let secs = Duration::from_secs;
        // Read at `start`, taking `took`: seconds until the next read is due.
        let wait = |w: &mut Workspaces, start: u64, took: u64, read| {
            assert_eq!(w.due([cwd()], t0 + secs(start)), vec![cwd()]);
            w.apply_read(&cwd(), read, secs(took));
            w.dirs[&cwd()].wait.as_secs()
        };
        // A fast read: due after the shortest wait. Three seconds of reading
        // lets thirty pass.
        assert_eq!(wait(&mut w, 0, 0, Ok(Some(git("feat", 1)))), 15);
        assert_eq!(wait(&mut w, 15, 3, Ok(Some(git("feat", 1)))), 30);
        assert!(w.due([cwd()], t0 + secs(44)).is_empty());
        // A timeout is a slow read like any other.
        assert_eq!(wait(&mut w, 45, 3, Err(timeout())), 30);
        assert_eq!(wait(&mut w, 75, 0, Ok(Some(git("feat", 1)))), 15);
    }

    #[test]
    fn git_that_cannot_answer_keeps_the_branch_and_marks_the_count() {
        let mut w = Workspaces::default();
        w.due([cwd()], Instant::now());
        // Nothing read yet: the count is unknown, not clean.
        w.apply_read(&cwd(), Err(timeout()), FAST);
        assert_eq!(w.get(&cwd()).unwrap().changes.label(), "changes ?");
        w.apply_read(&cwd(), Ok(Some(git("feat", 3))), FAST);
        w.apply_read(&cwd(), Err(timeout()), FAST);
        let kept = w.get(&cwd()).unwrap();
        assert_eq!(kept.branch.as_deref(), Some("feat"));
        assert_eq!(kept.changes.label(), "changes ?");
    }

    #[test]
    fn a_directory_no_longer_live_is_forgotten() {
        let mut w = Workspaces::default();
        let now = Instant::now();
        w.due([cwd()], now);
        w.apply_read(&cwd(), Ok(Some(git("feat", 1))), FAST);
        assert!(w.get(&cwd()).is_some());
        w.due([], now);
        assert!(w.get(&cwd()).is_none());
        // A read still under way when it stopped being live is dropped.
        w.apply_read(&cwd(), Ok(Some(git("feat", 1))), FAST);
        assert!(w.get(&cwd()).is_none());
    }

    #[test]
    fn expire_reads_again_at_once() {
        let mut w = Workspaces::default();
        let now = Instant::now();
        w.due([cwd()], now);
        w.apply_read(&cwd(), Ok(Some(git("feat", 1))), Duration::from_secs(5));
        assert!(w.due([cwd()], now).is_empty());
        w.expire();
        assert_eq!(w.due([cwd()], now), vec![cwd()]);
    }
}
