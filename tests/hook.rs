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
        &["hook", "stop"],
        &["hook", "permission", "claude", "--help"],
    ] {
        let out = hook(args);
        assert!(out.status.success(), "{args:?}");
        assert!(out.stdout.is_empty(), "{args:?}");
    }
}

#[test]
fn other_mistyped_commands_still_fail() {
    let out = hook(&["lsit"]);
    assert!(!out.status.success());
}
