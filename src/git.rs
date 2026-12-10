//! Git observation for a session's cwd. Absence of git, or a cwd outside a
//! repository, yields `None`; the session is still usable.

use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::model::{Changes, Workspace};
use crate::providers::AdapterError;
use crate::providers::process::{find_in_absolute_path, run_read_only};

const GIT_TIMEOUT: Duration = Duration::from_secs(3);

/// Ahead of every read of the work tree: take no index lock, start no
/// fsmonitor program, and reach no remote (a partial clone would otherwise
/// fetch the objects it lacks). git's own fsmonitor daemon is off too, which
/// makes a tree that relies on it slower to read, and so read less often.
const QUIET: [&str; 5] = [
    "--no-optional-locks",
    "-c",
    "core.fsmonitor=false",
    "-c",
    "protocol.allow=never",
];

/// git from an absolute `PATH` entry: a relative one would be looked up in
/// the session's directory, where git is run.
pub fn git_binary() -> Option<PathBuf> {
    find_in_absolute_path("git")
}

/// Current branch and uncommitted work of `cwd`. Detached HEAD gives no
/// branch; an unborn branch is still named. `Ok(None)` outside a repository
/// git will read, in a directory that is gone, or without git; `Err` when git
/// could not say (a timeout on a large tree, say), which is not the same.
///
/// Agents run git in these same directories, so no read rewrites the index,
/// which would make an agent's own `git add` fail on `index.lock`:
/// `--no-optional-locks` keeps `status` from it, and
/// `diff.autoRefreshIndex=false` keeps `diff` from it. No fsmonitor, external
/// diff, or textconv program runs, and no remote is reached. Clean filters
/// set in git config for paths in `.gitattributes` still run, as for any
/// `git status` there.
pub async fn observe(cwd: &Path) -> Result<Option<Workspace>, AdapterError> {
    let Some(git) = git_binary() else {
        return Ok(None);
    };
    // The repository's own `status.showUntrackedFiles` applies: a huge tree
    // often sets it to `no` so status stays fast.
    let args = [
        "status",
        "--porcelain=v2",
        "-z",
        "--branch",
        "--no-ahead-behind",
        "--ignore-submodules=dirty",
    ];
    let out = match run_read_only(&git, &[&QUIET[..], &args[..]].concat(), Some(cwd), GIT_TIMEOUT).await {
        Ok(out) => out,
        // No work tree to count: not a repository, one git will not read
        // as this user, or a bare one (or the inside of `.git`).
        Err(AdapterError::CliFailed { ref stderr, .. })
            if [
                "not a git repository",
                "dubious ownership",
                "must be run in a work tree",
            ]
            .iter()
            .any(|m| stderr.contains(m)) =>
        {
            return Ok(None);
        }
        Err(AdapterError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let status = Status::parse(&out.stdout);
    // Only tracked files have lines to count, and only against a commit.
    let lines = if status.files == 0 {
        Some((0, 0))
    } else if status.unborn {
        None
    } else {
        numstat(&git, cwd).await.ok()
    };
    Ok(Some(Workspace {
        branch: status.branch,
        changes: Changes::Counted {
            files: status.files,
            lines,
            untracked: status.untracked,
        },
    }))
}

/// Lines added and removed in tracked files since HEAD, never
/// rewriting the index (see `observe`).
async fn numstat(git: &Path, cwd: &Path) -> Result<(u32, u32), AdapterError> {
    let diff = [
        "-c",
        "diff.autoRefreshIndex=false",
        "diff",
        "--no-ext-diff",
        "--no-textconv",
        "--numstat",
        "--no-relative",
        "--ignore-submodules=dirty",
        "HEAD",
        "--",
    ];
    let out = run_read_only(git, &[&QUIET[..], &diff[..]].concat(), Some(cwd), GIT_TIMEOUT).await?;
    Ok(sum_numstat(&String::from_utf8_lossy(&out.stdout)))
}

/// What `git status --porcelain=v2 -z --branch` says.
#[derive(Debug, PartialEq, Eq)]
struct Status {
    /// `None` on a detached HEAD.
    branch: Option<String>,
    /// No commit yet.
    unborn: bool,
    /// Changed tracked paths: one per entry, though a rename or copy
    /// (`2 ...`) is followed by its source path as a field of its own.
    files: u32,
    /// Untracked entries (`? ...`); a new directory is one.
    untracked: u32,
}

impl Status {
    fn parse(out: &[u8]) -> Self {
        let mut status = Status {
            branch: None,
            unborn: false,
            files: 0,
            untracked: 0,
        };
        let mut fields = out.split(|b| *b == 0).filter(|f| !f.is_empty());
        while let Some(field) = fields.next() {
            if let Some(head) = field.strip_prefix(b"# branch.head ") {
                status.branch = (head != b"(detached)").then(|| String::from_utf8_lossy(head).into_owned());
            } else if field == b"# branch.oid (initial)" {
                status.unborn = true;
            } else if field.starts_with(b"? ") {
                status.untracked += 1;
            } else if !field.starts_with(b"# ") {
                status.files += 1;
                if field.starts_with(b"2 ") {
                    fields.next();
                }
            }
        }
        status
    }
}

/// Added and removed lines from `git diff --numstat`. Binary files report
/// `-` and count for nothing.
fn sum_numstat(out: &str) -> (u32, u32) {
    out.lines().fold((0, 0), |(a, r), line| {
        let mut cols = line.split('\t');
        let add = cols.next().and_then(|c| c.parse::<u32>().ok()).unwrap_or(0);
        let del = cols.next().and_then(|c| c.parse::<u32>().ok()).unwrap_or(0);
        (a.saturating_add(add), r.saturating_add(del))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::process::run;

    #[tokio::test]
    async fn observes_the_branch_of_a_fresh_repo() {
        let Some(git) = git_binary() else {
            eprintln!("git not in PATH; skipping");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        run(
            &git,
            &["-c", "init.defaultBranch=main", "init", "-q"],
            Some(dir.path()),
            GIT_TIMEOUT,
        )
        .await
        .unwrap();
        let info = observe(dir.path()).await.unwrap().unwrap();
        assert_eq!(info.branch.as_deref(), Some("main"));
        // From a subdirectory too.
        let sub = dir.path().join("sub");
        std::fs::create_dir(&sub).unwrap();
        assert_eq!(
            observe(&sub).await.unwrap().unwrap().branch.as_deref(),
            Some("main")
        );
        // The inside of `.git` has no work tree.
        assert!(observe(&dir.path().join(".git")).await.unwrap().is_none());
    }

    #[test]
    fn status_gives_the_branch_and_counts_a_rename_once() {
        let out = [
            "# branch.oid 0123456789abcdef0123456789abcdef01234567",
            "# branch.head feat",
            "1 .M N... 100644 100644 100644 a b src/a.rs",
            "2 R. N... 100644 100644 100644 a b R100 new.rs",
            "old.rs",
            "? notes.txt",
            "",
        ]
        .join("\0");
        let status = Status::parse(out.as_bytes());
        assert_eq!(status.branch.as_deref(), Some("feat"));
        assert!(!status.unborn);
        assert_eq!(status.files, 2);
        assert_eq!(status.untracked, 1);
        let detached = Status::parse(b"# branch.oid 01\0# branch.head (detached)\0");
        assert_eq!(
            detached,
            Status {
                branch: None,
                unborn: false,
                files: 0,
                untracked: 0
            }
        );
        assert!(Status::parse(b"# branch.oid (initial)\0# branch.head main\0").unborn);
    }

    #[test]
    fn numstat_sums_lines_and_skips_binary() {
        assert_eq!(
            sum_numstat("10\t2\tsrc/a.rs\n-\t-\tlogo.png\n3\t0\tb => c\n"),
            (13, 2)
        );
    }

    #[tokio::test]
    async fn counts_uncommitted_work() {
        let Some(git) = git_binary() else {
            eprintln!("git not in PATH; skipping");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let git_in = |args: &'static [&'static str]| {
            let git = git.clone();
            let dir = dir.path().to_path_buf();
            async move { run(&git, args, Some(&dir), GIT_TIMEOUT).await.unwrap() }
        };
        git_in(&["-c", "init.defaultBranch=main", "init", "-q"]).await;
        std::fs::write(dir.path().join("a.txt"), "one\ntwo\n").unwrap();
        std::fs::write(dir.path().join("b.txt"), "same\n").unwrap();
        git_in(&["add", "a.txt", "b.txt"]).await;
        // Before the first commit there is nothing to count lines against.
        let unborn = observe(dir.path()).await.unwrap().unwrap();
        assert_eq!(unborn.branch.as_deref(), Some("main"));
        assert_eq!(unborn.changes.label(), "2 files (lines ?)");
        git_in(&[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.com",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-q",
            "-m",
            "init",
        ])
        .await;
        let clean = observe(dir.path()).await.unwrap().unwrap().changes;
        assert_eq!(
            clean,
            Changes::Counted {
                files: 0,
                lines: Some((0, 0)),
                untracked: 0
            }
        );

        // An fsmonitor program the repository names, which leaves a mark if
        // git runs it. Then a file whose content is unchanged but whose
        // timestamp is not, which is what makes `git diff` refresh the index
        // by default. New files are listed whatever the user's own config.
        let marks = tempfile::tempdir().unwrap();
        let fsmonitor = marks.path().join("fsmonitor");
        let mark = marks.path().join("ran");
        std::fs::write(&fsmonitor, format!("#!/bin/sh\ntouch '{}'\n", mark.display())).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&fsmonitor, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        for (key, value) in [
            ("core.fsmonitor", fsmonitor.to_str().unwrap()),
            ("status.showUntrackedFiles", "normal"),
        ] {
            run(&git, &["config", key, value], Some(dir.path()), GIT_TIMEOUT)
                .await
                .unwrap();
        }
        std::fs::File::options()
            .write(true)
            .open(dir.path().join("b.txt"))
            .unwrap()
            .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(3600))
            .unwrap();
        std::fs::write(dir.path().join("a.txt"), "one\nthree\nfour\n").unwrap();
        std::fs::write(dir.path().join("new.txt"), "x\n").unwrap();
        let index = std::fs::read(dir.path().join(".git/index")).unwrap();
        let dirty = observe(dir.path()).await.unwrap().unwrap().changes;
        assert_eq!(
            dirty,
            Changes::Counted {
                files: 1,
                lines: Some((2, 1)),
                untracked: 1
            }
        );
        // Observing must not rewrite the index an agent in the same tree is
        // using, nor run the repository's fsmonitor.
        assert_eq!(std::fs::read(dir.path().join(".git/index")).unwrap(), index);
        assert!(!mark.exists());
    }

    #[tokio::test]
    async fn non_repo_is_none() {
        if git_binary().is_none() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let outside = dir.path().join("plain dir with spaces");
        std::fs::create_dir(&outside).unwrap();
        // A temp dir under a repo would still resolve; guard against that.
        if observe(dir.path()).await.unwrap().is_some() {
            eprintln!("temp dir is inside a git repo; skipping");
            return;
        }
        assert!(observe(&outside).await.unwrap().is_none());
        // Nor is a directory that is gone.
        assert!(observe(&outside.join("gone")).await.unwrap().is_none());
    }
}
