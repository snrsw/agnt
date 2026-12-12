//! Child-process helpers shared by the adapters. Arguments are always passed
//! as arrays; user input never becomes part of a shell string.

use std::path::{Path, PathBuf};
use std::process::Output;
use std::time::Duration;

use tokio::process::Command;

use super::AdapterError;

pub const VERSION_TIMEOUT: Duration = Duration::from_secs(5);

/// Locate an executable on `PATH` without invoking a shell.
pub fn find_in_path(name: &str) -> Option<PathBuf> {
    find_where(name, |_| true)
}

/// `find_in_path` over absolute entries only, for a program run in another
/// directory, where a relative entry would be looked up.
pub fn find_in_absolute_path(name: &str) -> Option<PathBuf> {
    find_where(name, Path::is_absolute)
}

fn find_where(name: &str, keep: impl Fn(&Path) -> bool) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .filter(|dir| keep(dir))
        .map(|dir| dir.join(name))
        .find(|candidate| is_executable(candidate))
}

#[cfg(unix)]
pub fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

#[cfg(not(unix))]
pub fn is_executable(path: &Path) -> bool {
    path.is_file()
}

/// Run `program args...` in `cwd` with a timeout. Non-zero exit is an error
/// carrying stderr; the child is killed on timeout.
pub async fn run(
    program: &Path,
    args: &[&str],
    cwd: Option<&Path>,
    timeout: Duration,
) -> Result<Output, AdapterError> {
    run_with(program, args, cwd, timeout, |_| {}).await
}

/// `run` for the git reads agnt makes on its own in session directories.
/// The child's `PATH` keeps only absolute entries, so nothing the directory
/// holds is run by name. Variables in agnt's own environment that point git
/// at another repository, index, or object store are dropped, so the read is
/// of the directory itself. Messages are in English, so a caller can tell
/// one failure from another.
pub async fn run_read_only(
    program: &Path,
    args: &[&str],
    cwd: Option<&Path>,
    timeout: Duration,
) -> Result<Output, AdapterError> {
    run_read_only_env(program, args, cwd, timeout, &[], &[]).await
}

/// `run_read_only` with the variables in `env` set and those in `remove`
/// dropped too, for a program other than git that runs git itself (`gh`).
pub async fn run_read_only_env(
    program: &Path,
    args: &[&str],
    cwd: Option<&Path>,
    timeout: Duration,
    env: &[(&str, &str)],
    remove: &[&str],
) -> Result<Output, AdapterError> {
    run_with(program, args, cwd, timeout, |cmd| {
        for (k, v) in env {
            cmd.env(k, v);
        }
        for var in remove {
            cmd.env_remove(var);
        }
        if let Some(path) = std::env::var_os("PATH") {
            let absolute = std::env::split_paths(&path).filter(|d| d.is_absolute());
            if let Ok(joined) = std::env::join_paths(absolute) {
                cmd.env("PATH", joined);
            }
        }
        cmd.env("LC_ALL", "C");
        // A partial clone fetches objects it lacks unless told not to, and a
        // user's `protocol.<name>.allow` can outrank `protocol.allow=never`.
        cmd.env("GIT_NO_LAZY_FETCH", "1");
        for var in [
            "GIT_DIR",
            "GIT_WORK_TREE",
            "GIT_INDEX_FILE",
            "GIT_COMMON_DIR",
            "GIT_OBJECT_DIRECTORY",
            "GIT_ALTERNATE_OBJECT_DIRECTORIES",
            "GIT_NAMESPACE",
        ] {
            cmd.env_remove(var);
        }
    })
    .await
}

async fn run_with(
    program: &Path,
    args: &[&str],
    cwd: Option<&Path>,
    timeout: Duration,
    configure: impl FnOnce(&mut Command),
) -> Result<Output, AdapterError> {
    let command_label = format!(
        "{} {}",
        program.file_name().unwrap_or_default().to_string_lossy(),
        args.join(" ")
    )
    .trim_end()
    .to_string();

    let mut cmd = Command::new(program);
    cmd.args(args)
        .kill_on_drop(true)
        .stdin(std::process::Stdio::null());
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    configure(&mut cmd);

    let output = match tokio::time::timeout(timeout, cmd.output()).await {
        Ok(result) => result?,
        Err(_) => {
            return Err(AdapterError::Timeout {
                command: command_label,
                timeout_ms: timeout.as_millis() as u64,
            });
        }
    };
    if !output.status.success() {
        return Err(AdapterError::CliFailed {
            command: command_label,
            status: output.status.to_string(),
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
        });
    }
    Ok(output)
}

/// First line of `<program> --version`.
pub async fn version_of(program: Option<&Path>, name: &str) -> Result<String, AdapterError> {
    let program = program.ok_or_else(|| AdapterError::CliMissing {
        binary: name.to_string(),
    })?;
    let out = run(program, &["--version"], None, VERSION_TIMEOUT).await?;
    let text = String::from_utf8_lossy(&out.stdout);
    Ok(text.lines().next().unwrap_or_default().trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_sh_and_not_nonsense() {
        assert!(find_in_path("sh").is_some());
        assert!(find_in_path("agnt-definitely-missing-binary").is_none());
    }

    #[tokio::test]
    async fn failing_command_reports_stderr() {
        let sh = find_in_path("sh").unwrap();
        let err = run(&sh, &["-c", "echo bad >&2; exit 3"], None, VERSION_TIMEOUT)
            .await
            .unwrap_err();
        match err {
            AdapterError::CliFailed { stderr, .. } => assert_eq!(stderr, "bad"),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[tokio::test]
    async fn read_only_env_sets_and_drops_variables() {
        let sh = find_in_absolute_path("sh").unwrap();
        // HOME is in any test's environment, so dropping it shows.
        assert!(std::env::var_os("HOME").is_some());
        let out = run_read_only_env(
            &sh,
            &["-c", "echo \"${HOME-unset} ${AGNT_TEST_SET-unset}\""],
            None,
            VERSION_TIMEOUT,
            &[("AGNT_TEST_SET", "yes")],
            &["HOME"],
        )
        .await
        .unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "unset yes");
    }

    #[tokio::test]
    async fn timeout_kills_child() {
        let sh = find_in_path("sh").unwrap();
        let err = run(&sh, &["-c", "sleep 5"], None, Duration::from_millis(100))
            .await
            .unwrap_err();
        assert!(matches!(err, AdapterError::Timeout { .. }));
    }
}
