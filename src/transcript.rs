//! Conversation turns, read from the files each tool already writes.
//!
//! Claude Code keeps one JSONL file per conversation under
//! `~/.claude/projects/<cwd slug>/<session id>.jsonl`; Codex keeps rollout
//! files under `~/.codex/sessions`. User and assistant text is kept, and each
//! tool call as one line naming the tool and what it acted on. Unknown
//! records are skipped, so a newer format yields fewer turns rather than an
//! error.

use std::collections::HashMap;
use std::io::BufRead;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde_json::Value;

use crate::model::text;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    User,
    Assistant,
    /// A tool call the assistant made. Its text is one line: the tool, then
    /// the start of its main argument (`Bash cargo test`).
    Tool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Turn {
    pub role: Role,
    pub text: String,
    /// When the tool wrote it, where the record says.
    pub at: Option<DateTime<Utc>>,
    /// A tool call the tool reported as failed. Only Claude Code says so.
    pub failed: bool,
}

impl Turn {
    pub fn new(role: Role, text: impl Into<String>) -> Self {
        Self {
            role,
            text: text.into(),
            at: None,
            failed: false,
        }
    }
}

/// Messages the tools inject on the user's side — command wrappers,
/// reminders, environment blocks. They start with a tag.
fn is_injected(s: &str) -> bool {
    s.trim_start().starts_with('<')
}

/// Sanitize each line but keep the line breaks, which the panel wraps on.
fn push(turns: &mut Vec<Turn>, role: Role, raw: &str, at: Option<DateTime<Utc>>) {
    if role == Role::User && is_injected(raw) {
        return;
    }
    let text = raw
        .trim()
        .lines()
        .map(text::sanitize)
        .collect::<Vec<_>>()
        .join("\n");
    if !text.is_empty() {
        turns.push(Turn {
            at,
            ..Turn::new(role, text)
        });
    }
}

/// The arguments that say what a call acts on, most telling first.
const SUBJECT_KEYS: [&str; 12] = [
    "command",
    "cmd",
    "file_path",
    "notebook_path",
    "path",
    "pattern",
    "url",
    "query",
    "skill",
    "subagent_type",
    "description",
    "prompt",
];

/// `name` and the first line of what the call acts on, on one line.
fn tool_line(name: &str, subject: Option<&str>) -> String {
    let name = text::sanitize(name);
    let subject = subject
        .and_then(|s| s.lines().map(str::trim).find(|l| !l.is_empty()))
        .map(|s| text::sanitize(&s.split_whitespace().collect::<Vec<_>>().join(" ")));
    match subject {
        Some(s) if !s.is_empty() => format!("{name} {s}"),
        _ => name,
    }
}

/// The subject of a call from its JSON arguments. A command given as an
/// argument list is shown as the script it runs (`bash -lc '<script>'`) or
/// joined with spaces.
fn subject(input: &Value) -> Option<String> {
    SUBJECT_KEYS.iter().find_map(|k| match input.get(*k)? {
        Value::String(s) => Some(s.clone()),
        Value::Array(parts) => {
            let parts: Vec<&str> = parts.iter().filter_map(Value::as_str).collect();
            match parts.as_slice() {
                [_, flag, script] if flag.starts_with('-') && flag.ends_with('c') => Some(script.to_string()),
                _ if parts.is_empty() => None,
                _ => Some(parts.join(" ")),
            }
        }
        _ => None,
    })
}

fn timestamp(v: &Value) -> Option<DateTime<Utc>> {
    v.get("timestamp")
        .and_then(Value::as_str)
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|t| t.with_timezone(&Utc))
}

fn records(reader: impl BufRead) -> impl Iterator<Item = Value> {
    reader
        .lines()
        .map_while(Result::ok)
        .filter_map(|l| serde_json::from_str(&l).ok())
}

/// Parse a Claude Code conversation file.
pub fn parse_claude(reader: impl BufRead) -> Vec<Turn> {
    let mut turns = Vec::new();
    // Where each tool call landed, so its result can mark it failed.
    let mut calls: HashMap<String, usize> = HashMap::new();
    for v in records(reader) {
        let role = match v.get("type").and_then(Value::as_str) {
            Some("user") => Role::User,
            Some("assistant") => Role::Assistant,
            _ => continue,
        };
        // A subagent's turns and tool-injected messages are not the conversation.
        if v.get("isSidechain").and_then(Value::as_bool) == Some(true)
            || v.get("isMeta").and_then(Value::as_bool) == Some(true)
        {
            continue;
        }
        let at = timestamp(&v);
        match v.pointer("/message/content") {
            Some(Value::String(s)) => push(&mut turns, role, s, at),
            // Text and tool calls; thinking is dropped, and a tool's result
            // only says whether the call failed.
            Some(Value::Array(blocks)) => {
                for b in blocks {
                    match b.get("type").and_then(Value::as_str) {
                        Some("text") => push(
                            &mut turns,
                            role,
                            b.get("text").and_then(Value::as_str).unwrap_or(""),
                            at,
                        ),
                        Some("tool_use") if role == Role::Assistant => {
                            let name = b.get("name").and_then(Value::as_str).unwrap_or("tool");
                            let input = b.get("input").unwrap_or(&Value::Null);
                            if let Some(id) = b.get("id").and_then(Value::as_str) {
                                calls.insert(id.to_string(), turns.len());
                            }
                            turns.push(Turn {
                                at,
                                ..Turn::new(Role::Tool, tool_line(name, subject(input).as_deref()))
                            });
                        }
                        Some("tool_result") if b.get("is_error").and_then(Value::as_bool) == Some(true) => {
                            if let Some(&i) = b
                                .get("tool_use_id")
                                .and_then(Value::as_str)
                                .and_then(|id| calls.get(id))
                            {
                                turns[i].failed = true;
                            }
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    turns
}

/// The file a Codex `apply_patch` touches first, from its patch text.
/// The first tool a Codex `exec` script calls, and the command it passes:
/// `await tools.exec_command({cmd:"cargo test"})` is `exec_command` and
/// `cargo test`. The script itself says little on one line.
fn script_call(script: &str) -> Option<(&str, Option<&str>)> {
    let rest = &script[script.find("tools.")? + "tools.".len()..];
    let name = &rest[..rest.find(|c: char| !(c.is_alphanumeric() || c == '_'))?];
    if name.is_empty() {
        return None;
    }
    let args = &rest[name.len()..];
    let args = &args[..args.find(')').unwrap_or(args.len())];
    let cmd = ["cmd:\"", "\"cmd\":\"", "command:\""].iter().find_map(|k| {
        let s = &args[args.find(k)? + k.len()..];
        Some(&s[..s.find('"').unwrap_or(s.len())])
    });
    Some((name, cmd))
}

fn patched_file(patch: &str) -> Option<&str> {
    patch.lines().find_map(|l| {
        ["*** Update File: ", "*** Add File: ", "*** Delete File: "]
            .iter()
            .find_map(|p| l.strip_prefix(p))
    })
}

/// Parse a Codex rollout file from its `response_item` records, the one
/// record kind every rollout format seen so far writes. (Newer CLI rollouts
/// no longer write the `event_msg` user/agent messages.)
pub fn parse_codex(reader: impl BufRead) -> Vec<Turn> {
    let mut turns = Vec::new();
    for v in records(reader) {
        if v.get("type").and_then(Value::as_str) != Some("response_item") {
            continue;
        }
        let Some(p) = v.get("payload") else {
            continue;
        };
        let at = timestamp(&v);
        let name = p.get("name").and_then(Value::as_str).unwrap_or("tool");
        match p.get("type").and_then(Value::as_str) {
            Some("message") => {
                let role = match p.get("role").and_then(Value::as_str) {
                    Some("user") => Role::User,
                    Some("assistant") => Role::Assistant,
                    // developer and system prompts are not the conversation.
                    _ => continue,
                };
                for b in p.get("content").and_then(Value::as_array).into_iter().flatten() {
                    push(
                        &mut turns,
                        role,
                        b.get("text").and_then(Value::as_str).unwrap_or(""),
                        at,
                    );
                }
            }
            // Arguments are a JSON string.
            Some("function_call") => {
                let args = p
                    .get("arguments")
                    .and_then(Value::as_str)
                    .and_then(|a| serde_json::from_str::<Value>(a).ok())
                    .unwrap_or(Value::Null);
                turns.push(Turn {
                    at,
                    ..Turn::new(Role::Tool, tool_line(name, subject(&args).as_deref()))
                });
            }
            // Free-form input: a patch, or a script.
            Some("custom_tool_call") => {
                let input = p.get("input").and_then(Value::as_str).unwrap_or("");
                let line = match script_call(input) {
                    Some((tool, cmd)) => tool_line(tool, cmd),
                    None => tool_line(name, Some(patched_file(input).unwrap_or(input))),
                };
                turns.push(Turn {
                    at,
                    ..Turn::new(Role::Tool, line)
                });
            }
            Some("web_search_call") => {
                let query = p.pointer("/action/query").and_then(Value::as_str);
                turns.push(Turn {
                    at,
                    ..Turn::new(Role::Tool, tool_line("web_search", query))
                });
            }
            _ => {}
        }
    }
    turns
}

/// Read `path` with `parse` and keep the last `max_turns` messages, with the
/// tool calls between them.
pub fn read_tail(
    path: &Path,
    parse: fn(std::io::BufReader<std::fs::File>) -> Vec<Turn>,
    max_turns: usize,
) -> std::io::Result<Vec<Turn>> {
    Ok(tail(
        parse(std::io::BufReader::new(std::fs::File::open(path)?)),
        max_turns,
    ))
}

/// The last `max_messages` user and assistant turns and the tool calls
/// among and after them. Tool calls do not count, so a long run of them
/// cannot push the messages out.
fn tail(mut turns: Vec<Turn>, max_messages: usize) -> Vec<Turn> {
    if max_messages == 0 {
        return Vec::new();
    }
    let mut seen = 0;
    let start = turns
        .iter()
        .rposition(|t| {
            if t.role != Role::Tool {
                seen += 1;
            }
            seen == max_messages
        })
        .unwrap_or(0);
    turns.split_off(start)
}

pub fn default_claude_home() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("CLAUDE_CONFIG_DIR").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(dir));
    }
    std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".claude"))
}

/// Find `<session id>.jsonl` under any project directory. The directory is
/// named after the starting cwd, but a session that moved into a worktree
/// keeps its file elsewhere, so every directory is checked.
pub fn find_claude(home: &Path, session_id: &str) -> Option<PathBuf> {
    let name = format!("{session_id}.jsonl");
    std::fs::read_dir(home.join("projects"))
        .ok()?
        .flatten()
        .map(|e| e.path().join(&name))
        .find(|p| p.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pairs(turns: &[Turn]) -> Vec<(Role, &str)> {
        turns.iter().map(|t| (t.role, t.text.as_str())).collect()
    }

    #[test]
    fn claude_keeps_user_and_assistant_text() {
        let body = [
            r#"{"type":"permission-mode","permissionMode":"auto"}"#,
            r#"{"type":"user","message":{"role":"user","content":"fix the bug"}}"#,
            r#"{"type":"user","isMeta":true,"message":{"role":"user","content":"hidden"}}"#,
            r#"{"type":"user","message":{"role":"user","content":"<command-name>/clear</command-name>"}}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"thinking","thinking":"..."}]}}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"Looking."},{"type":"tool_use","name":"Bash"}]}}"#,
            r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","content":"ok"}]}}"#,
            r#"{"type":"assistant","isSidechain":true,"message":{"content":"subagent"}}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"Fixed."}]}}"#,
            "not json",
        ]
        .join("\n");
        assert_eq!(
            pairs(&parse_claude(body.as_bytes())),
            vec![
                (Role::User, "fix the bug"),
                (Role::Assistant, "Looking."),
                (Role::Tool, "Bash"),
                (Role::Assistant, "Fixed.")
            ]
        );
    }

    /// Shapes from a codex-cli rollout captured on 2026-10-18.
    #[test]
    fn codex_reads_response_item_messages() {
        let body = [
            r#"{"type":"session_meta","payload":{"session_id":"t1"}}"#,
            r#"{"type":"response_item","payload":{"type":"message","role":"developer","content":[{"type":"input_text","text":"rules"}]}}"#,
            r#"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"<environment_context>"}]}}"#,
            r#"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"add a test"}]}}"#,
            r#"{"type":"response_item","payload":{"type":"custom_tool_call","name":"exec"}}"#,
            r#"{"type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"Added."}]}}"#,
        ]
        .join("\n");
        assert_eq!(
            pairs(&parse_codex(body.as_bytes())),
            vec![
                (Role::User, "add a test"),
                (Role::Tool, "exec"),
                (Role::Assistant, "Added.")
            ]
        );
    }

    /// A tool call is one line naming what it acted on; Claude's error
    /// result marks it failed, and each turn keeps its record's time.
    #[test]
    fn claude_tool_calls_are_one_line_each_and_failures_are_marked() {
        let body = [
            r#"{"type":"assistant","timestamp":"2026-12-15T03:40:11.037Z","message":{"content":[{"type":"tool_use","id":"t1","name":"Bash","input":{"command":"cargo test\n--quiet","description":"Run tests"}}]}}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"t2","name":"Edit","input":{"file_path":"src/app.rs","old_string":"a"}}]}}"#,
            r#"{"type":"user","message":{"content":[{"tool_use_id":"t1","type":"tool_result","content":"boom","is_error":true}]}}"#,
            r#"{"type":"user","message":{"content":[{"tool_use_id":"t2","type":"tool_result","content":"ok","is_error":false}]}}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"t3","name":"TodoWrite","input":{"todos":[]}}]}}"#,
        ]
        .join("\n");
        let turns = parse_claude(body.as_bytes());
        assert_eq!(
            pairs(&turns),
            vec![
                (Role::Tool, "Bash cargo test"),
                (Role::Tool, "Edit src/app.rs"),
                (Role::Tool, "TodoWrite"),
            ]
        );
        assert_eq!(
            turns.iter().map(|t| t.failed).collect::<Vec<_>>(),
            [true, false, false]
        );
        assert_eq!(turns[0].at, Some("2026-12-15T03:40:11.037Z".parse().unwrap()));
        assert_eq!(turns[1].at, None);
    }

    /// The call shapes seen in codex-cli rollouts up to 0.177.
    #[test]
    fn codex_tool_calls_name_what_they_act_on() {
        let body = [
            r#"{"type":"response_item","timestamp":"2026-09-03T13:47:41.398Z","payload":{"type":"function_call","name":"exec_command","arguments":"{\"cmd\":\"rg -n foo src\",\"workdir\":\"/w\"}"}}"#,
            r#"{"type":"response_item","payload":{"type":"function_call","name":"shell","arguments":"{\"command\":[\"bash\",\"-lc\",\"cargo build\"]}"}}"#,
            r#"{"type":"response_item","payload":{"type":"function_call","name":"shell","arguments":"{\"command\":[\"ls\",\"-la\"]}"}}"#,
            r#"{"type":"response_item","payload":{"type":"custom_tool_call","name":"apply_patch","input":"*** Begin Patch\n*** Update File: src/lib.rs\n@@\n"}}"#,
            r#"{"type":"response_item","payload":{"type":"custom_tool_call","name":"exec","input":"const r = await tools.exec_command({cmd:\"sed -n 1,9p a.rs\", yield_time_ms: 1000});\ntext(r)"}}"#,
            r#"{"type":"response_item","payload":{"type":"custom_tool_call","name":"exec","input":"const r = await tools.write_stdin({session_id: 4});"}}"#,
            r#"{"type":"response_item","payload":{"type":"function_call_output","call_id":"c","output":"x"}}"#,
            r#"{"type":"response_item","payload":{"type":"web_search_call","action":{"type":"search","query":"ratatui scroll"}}}"#,
            r#"{"type":"response_item","payload":{"type":"function_call","name":"update_plan","arguments":"not json"}}"#,
        ]
        .join("\n");
        let turns = parse_codex(body.as_bytes());
        assert_eq!(
            pairs(&turns),
            vec![
                (Role::Tool, "exec_command rg -n foo src"),
                (Role::Tool, "shell cargo build"),
                (Role::Tool, "shell ls -la"),
                (Role::Tool, "apply_patch src/lib.rs"),
                (Role::Tool, "exec_command sed -n 1,9p a.rs"),
                (Role::Tool, "write_stdin"),
                (Role::Tool, "web_search ratatui scroll"),
                (Role::Tool, "update_plan"),
            ]
        );
        assert!(turns[0].at.is_some());
    }

    /// The limit counts messages only, so a long run of tool calls keeps
    /// the messages around it.
    #[test]
    fn the_tail_counts_messages_not_tool_calls() {
        let t = |role, s: &str| Turn::new(role, s);
        let turns = vec![
            t(Role::User, "one"),
            t(Role::Tool, "a"),
            t(Role::Assistant, "two"),
            t(Role::Tool, "b"),
            t(Role::Tool, "c"),
            t(Role::User, "three"),
            t(Role::Tool, "d"),
        ];
        let texts = |n| -> Vec<String> { tail(turns.clone(), n).into_iter().map(|t| t.text).collect() };
        assert_eq!(texts(2), ["two", "b", "c", "three", "d"]);
        assert_eq!(texts(3).len(), 7);
        assert_eq!(texts(9).len(), 7);
        assert!(texts(0).is_empty());
    }

    #[test]
    fn claude_file_is_found_in_any_project_directory() {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join("projects").join("-somewhere-else");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("abc.jsonl"), "").unwrap();
        assert_eq!(find_claude(home.path(), "abc"), Some(dir.join("abc.jsonl")));
        assert_eq!(find_claude(home.path(), "missing"), None);
    }
}
