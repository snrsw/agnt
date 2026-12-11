//! The permission hook as Claude Code and Codex run it: whatever happens, it
//! exits 0, and prints nothing unless a list answered.

use std::io::Write;
use std::process::{Command, Stdio};

fn hook(args: &[&str]) -> std::process::Output {
    let dir = tempfile::tempdir().unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_agnt"))
        .args(args)
        .env("AGNT_DATA_DIR", dir.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let input = br#"{"session_id":"s1","hook_event_name":"PermissionRequest","tool_name":"Bash","tool_input":{"command":"ls"}}"#;
    let _ = child.stdin.take().unwrap().write_all(input);
    child.wait_with_output().unwrap()
}

#[test]
fn without_a_list_the_hook_says_nothing() {
    let out = hook(&["hook", "permission", "claude"]);
    assert!(out.status.success());
    assert!(out.stdout.is_empty());
}

// A failing PermissionRequest hook shows an error, or denies the request
// where the hook is set to block on failure, so a hook
// line agnt cannot read must not fail like other mistyped commands.
#[test]
fn a_hook_line_agnt_cannot_read_decides_nothing() {
    for args in [
        &["hook", "permission", "gemini"][..],
        &["hook", "permission"],
        &["hook", "permission", "claude", "--later-flag"],
        &["hook", "permission", "claude", "--help"],
    ] {
        let out = hook(args);
        assert!(out.status.success(), "{args:?}");
        assert!(out.stdout.is_empty(), "{args:?}");
    }
}

#[test]
fn other_mistyped_commands_still_fail() {
    for args in [&["lsit"][..], &["hook", "instal"], &["hook", "stop"]] {
        let out = hook(args);
        assert!(!out.status.success(), "{args:?}");
    }
    // Run by a tool, a hook line agnt does not know fails without the exit
    // code (2) that would deny the request.
    assert_eq!(hook(&["hook", "permision", "claude"]).status.code(), Some(1));
}

#[cfg(unix)]
fn is_root() -> bool {
    use std::os::unix::fs::MetadataExt;
    let file = tempfile::NamedTempFile::new().unwrap();
    file.as_file().metadata().unwrap().uid() == 0
}

/// `agnt hook <args>` as a person runs it, with the tools' settings in
/// `home` and an `agnt` on PATH that is this build.
#[cfg(unix)]
fn setup(home: &std::path::Path, args: &[&str]) -> std::process::Output {
    let bin = home.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let agnt = bin.join("agnt");
    if !agnt.exists() {
        std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_agnt"), &agnt).unwrap();
    }
    Command::new(env!("CARGO_BIN_EXE_agnt"))
        .args(args)
        .env("HOME", home)
        .env("CLAUDE_CONFIG_DIR", home.join("claude"))
        .env("CODEX_HOME", home.join("codex"))
        .env("AGNT_DATA_DIR", home.join("data"))
        .env("PATH", &bin)
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

#[test]
#[cfg(unix)]
fn install_adds_the_hook_once_and_uninstall_takes_it_out() {
    // Not under /tmp, where anyone could swap the `agnt` on PATH, which
    // install rightly refuses.
    let home = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let settings = home.path().join("claude/settings.json");
    std::fs::create_dir_all(settings.parent().unwrap()).unwrap();
    let theirs = "{\n  \"model\": \"opus\",\n  \"hooks\": {\n    \"PreToolUse\": []\n  }\n}\n";
    std::fs::write(&settings, theirs).unwrap();

    let out = setup(home.path(), &["hook", "install"]);
    // Root refuses a build that another user owns, as it should; there is
    // nothing more to check then.
    if is_root() && String::from_utf8_lossy(&out.stderr).contains("owned by another user") {
        return;
    }
    assert!(out.status.success(), "{out:?}");
    let once = std::fs::read_to_string(&settings).unwrap();
    assert!(
        once.contains("\"command\": \"agnt hook permission claude\""),
        "{once}"
    );
    assert!(
        once.starts_with("{\n  \"model\": \"opus\",\n  \"hooks\": {\n    \"PreToolUse\": [],"),
        "{once}"
    );
    // No Codex here: it is skipped and said so, not created.
    assert!(!home.path().join("codex").exists());
    assert!(String::from_utf8_lossy(&out.stdout).contains("Codex: not found here"));

    assert!(setup(home.path(), &["hook", "install"]).status.success());
    assert_eq!(std::fs::read_to_string(&settings).unwrap(), once);

    assert!(setup(home.path(), &["hook", "uninstall"]).status.success());
    assert_eq!(std::fs::read_to_string(&settings).unwrap(), theirs);
}

#[test]
#[cfg(unix)]
fn a_mistyped_install_fails_out_loud_even_without_a_terminal() {
    let home = tempfile::tempdir().unwrap();
    let out = setup(home.path(), &["hook", "install", "claud"]);
    assert!(!out.status.success());
    assert!(!out.stderr.is_empty());
}
