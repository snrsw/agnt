//! Adding agnt's permission hook to Claude Code's and Codex's own settings,
//! and taking it out again: `agnt hook install` and `agnt hook uninstall`.
//!
//! Only agnt's own entry is touched. The rest of the file keeps its keys,
//! their order and its indentation; a file agnt cannot read is left as it
//! is; a hook already there, under any path to agnt, is not added twice. A
//! settings file that is a link is changed where it points, and one that
//! cannot be written (a link into a read-only store, say) is reported with
//! the lines to add by hand.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use serde_json::{Value, json};

use crate::model::Provider;
use crate::providers::process::{find_in_path, is_executable};
use crate::providers::{claude, codex};

/// The hook event agnt answers.
const EVENT: &str = "PermissionRequest";

/// The name a person knows each tool by.
fn tool_name(provider: Provider) -> &'static str {
    match provider {
        Provider::Claude => "Claude Code",
        Provider::Codex => "Codex",
    }
}

/// The user's own hook file for `provider`: never a project's, which would
/// reach only sessions started there.
pub fn settings_file(provider: Provider) -> Option<PathBuf> {
    match provider {
        Provider::Claude => crate::transcript::default_claude_home().map(|h| h.join("settings.json")),
        Provider::Codex => codex::default_codex_home().map(|h| h.join("hooks.json")),
    }
}

/// The hook line as the tool will run it: plain `agnt` when the `agnt` on
/// `PATH` is this binary, otherwise this binary's full path, so the hook
/// runs the agnt that installed it. A full path is refused where someone
/// else could swap the binary, since the tool runs it on every prompt.
pub fn hook_command(provider: Provider) -> Result<String, String> {
    let this = std::env::current_exe().ok().and_then(|p| p.canonicalize().ok());
    let on_path = find_in_path("agnt").and_then(|p| p.canonicalize().ok());
    let program = match this {
        Some(exe) if on_path.as_ref() != Some(&exe) => {
            if let Some(why) = unsafe_place(&exe) {
                return Err(format!(
                    "this agnt ({}) is {why}, and the hook would run it on every permission prompt. Put agnt where only you can change it, such as a directory on your PATH, and run this again",
                    exe.display()
                ));
            }
            codex::shell_quote(&exe.to_string_lossy())
        }
        _ => "agnt".to_string(),
    };
    Ok(format!("{program} hook permission {}", provider.as_str()))
}

/// Why `exe` is no place to run a hook from: it, or its directory, belongs
/// to someone other than the user (or root), or others may write to it.
#[cfg(unix)]
fn unsafe_place(exe: &Path) -> Option<&'static str> {
    use std::os::unix::fs::MetadataExt;
    let me = crate::approval::uid();
    for path in [Some(exe), exe.parent()].into_iter().flatten() {
        let Ok(meta) = std::fs::metadata(path) else {
            return Some("not readable");
        };
        if meta.uid() != me && meta.uid() != 0 {
            return Some("owned by another user");
        }
        if meta.mode() & 0o022 != 0 {
            return Some("writable by other users");
        }
    }
    None
}

#[cfg(not(unix))]
fn unsafe_place(_exe: &Path) -> Option<&'static str> {
    None
}

/// The program a hook line runs agnt's permission hook with (`agnt`, or a
/// path to it), or `None` when the line runs something else. The line may
/// carry more around it, such as `env X=1` before or a redirection after.
fn agnt_program(command: &str, provider: Provider) -> Option<String> {
    let words: Vec<&str> = command.split_whitespace().collect();
    let at = words
        .windows(3)
        .position(|w| w == ["hook", "permission", provider.as_str()])?;
    let name = words
        .get(at.checked_sub(1)?)?
        .trim_matches(|c| c == '\'' || c == '"');
    (name.rsplit('/').next() == Some("agnt")).then(|| words[..at].join(" "))
}

/// Whether a hook line runs agnt's permission hook for `provider`, by
/// whatever path to agnt it names.
pub fn is_agnt_hook(command: &str, provider: Provider) -> bool {
    agnt_program(command, provider).is_some()
}

/// Whether the program a hook line starts with is gone: a path that is no
/// longer an executable file (a build directory cleaned, a store path
/// collected), or a bare `agnt` no longer on `PATH`. A line that starts
/// some other way, such as `env ...`, is not judged.
fn program_gone(program: &str) -> bool {
    let p = program.trim_matches(|c| c == '\'' || c == '"');
    if p.starts_with('/') {
        !is_executable(Path::new(p))
    } else if p == "agnt" {
        find_in_path("agnt").is_none()
    } else {
        false
    }
}

/// The hook lines in `root` that run agnt's hook for `provider`.
fn agnt_hooks(root: &Value, provider: Provider) -> Vec<String> {
    let Some(groups) = root
        .get("hooks")
        .and_then(|h| h.get(EVENT))
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    groups
        .iter()
        .filter_map(|g| g.get("hooks").and_then(Value::as_array))
        .flatten()
        .filter_map(|h| h.get("command").and_then(Value::as_str))
        .filter(|c| is_agnt_hook(c, provider))
        .map(str::to_string)
        .collect()
}

/// A working hook line among `found`, if any.
fn working(found: &[String], provider: Provider) -> Option<&String> {
    found
        .iter()
        .find(|c| agnt_program(c, provider).is_some_and(|p| !program_gone(&p)))
}

/// What `install_into` did.
#[derive(Debug, PartialEq, Eq)]
enum Change {
    Added,
    /// The hook was there, but every entry named an agnt that is gone; they
    /// were replaced with one that runs this agnt.
    Replaced {
        was: String,
    },
    /// A working hook was there already.
    Present(String),
}

/// Make sure `root` runs agnt's hook for `provider`: leave a working entry
/// as it is, replace entries whose agnt is gone, or add one. A file whose
/// shape is not the tool's is refused rather than reshaped.
fn install_into(root: &mut Value, provider: Provider, command: &str) -> Result<Change, String> {
    let found = agnt_hooks(root, provider);
    if let Some(ok) = working(&found, provider) {
        return Ok(Change::Present(ok.clone()));
    }
    // Checked before anything is taken out, so a refused file stays whole.
    let file = root.as_object().ok_or("the file is not a JSON object")?;
    match file.get("hooks") {
        None => {}
        Some(Value::Object(hooks)) => {
            if hooks.get(EVENT).is_some_and(|e| !e.is_array()) {
                return Err("its `hooks.PermissionRequest` is not a list".into());
            }
        }
        Some(_) => return Err("its `hooks` is not an object".into()),
    }
    remove(root, provider);
    let file = root.as_object_mut().expect("checked above");
    let hooks = file.entry("hooks").or_insert_with(|| json!({}));
    let groups = hooks
        .as_object_mut()
        .expect("checked above")
        .entry(EVENT)
        .or_insert_with(|| json!([]));
    groups
        .as_array_mut()
        .expect("checked above")
        .push(json!({ "hooks": [{ "type": "command", "command": command }] }));
    Ok(match found.into_iter().next() {
        Some(was) => Change::Replaced { was },
        None => Change::Added,
    })
}

/// Take out every entry that runs agnt's hook for `provider`, then whatever
/// that left empty. Returns how many it took out.
fn remove(root: &mut Value, provider: Provider) -> usize {
    let Some(hooks) = root.get_mut("hooks").and_then(Value::as_object_mut) else {
        return 0;
    };
    let Some(groups) = hooks.get_mut(EVENT).and_then(Value::as_array_mut) else {
        return 0;
    };
    let mut removed = 0;
    let mut emptied = Vec::new();
    for (i, group) in groups.iter_mut().enumerate() {
        let Some(list) = group.get_mut("hooks").and_then(Value::as_array_mut) else {
            continue;
        };
        let before = list.len();
        list.retain(|h| {
            !h.get("command")
                .and_then(Value::as_str)
                .is_some_and(|c| is_agnt_hook(c, provider))
        });
        if list.len() < before {
            removed += before - list.len();
            if list.is_empty() {
                emptied.push(i);
            }
        }
    }
    for i in emptied.into_iter().rev() {
        groups.remove(i);
    }
    if removed > 0 && groups.is_empty() {
        hooks.shift_remove(EVENT);
        if hooks.is_empty()
            && let Some(file) = root.as_object_mut()
        {
            file.shift_remove("hooks");
        }
    }
    removed
}

/// The lines to add by hand where agnt cannot write the file.
fn snippet(command: &str) -> String {
    let root = json!({ "hooks": { EVENT: [{ "hooks": [{ "type": "command", "command": command }] }] } });
    serde_json::to_string_pretty(&root).unwrap_or_default()
}

/// A settings file as read: its text, to keep its layout, and its value.
struct SettingsFile {
    path: PathBuf,
    text: Option<String>,
    value: Value,
}

impl SettingsFile {
    fn load(path: &Path) -> Result<Self, String> {
        let text = match std::fs::read_to_string(path) {
            Ok(t) => Some(t),
            Err(e) if e.kind() == ErrorKind::NotFound => None,
            Err(e) => return Err(format!("could not read {}: {e}", path.display())),
        };
        let value = match text.as_deref() {
            Some(t) if !t.trim().is_empty() => serde_json::from_str(t).map_err(|e| {
                format!(
                    "{} is not JSON agnt can read ({e}); left as it is",
                    path.display()
                )
            })?,
            _ => json!({}),
        };
        Ok(Self {
            path: path.to_path_buf(),
            text,
            value,
        })
    }

    /// The text it was read from, if it had any.
    fn old_text(&self) -> Option<&str> {
        self.text.as_deref().filter(|t| !t.trim().is_empty())
    }

    /// Write the value back where the file really is (through a link), with
    /// the file's own indentation, final newline and permissions.
    fn save(&self) -> Result<(), String> {
        let link = std::fs::symlink_metadata(&self.path).is_ok_and(|m| m.file_type().is_symlink());
        let real = match self.path.canonicalize() {
            Ok(real) => real,
            // Writing here would put a file in the link's place.
            Err(_) if link => {
                return Err(format!(
                    "{} is a link to a file that does not exist; left as it is",
                    self.path.display()
                ));
            }
            Err(_) => self.path.clone(),
        };
        let indent = self.old_text().map(indent_of).unwrap_or("  ");
        let mut bytes = Vec::new();
        let formatter = serde_json::ser::PrettyFormatter::with_indent(indent.as_bytes());
        let mut ser = serde_json::Serializer::with_formatter(&mut bytes, formatter);
        serde::Serialize::serialize(&self.value, &mut ser).map_err(|e| e.to_string())?;
        if self.old_text().is_none_or(|t| t.ends_with('\n')) {
            bytes.push(b'\n');
        }
        let permissions = std::fs::metadata(&real).ok().map(|m| m.permissions());
        crate::storage::atomic::write_atomic_with(&real, &bytes, permissions).map_err(|e| {
            if real == self.path {
                format!("could not write {}: {e}", self.path.display())
            } else {
                format!(
                    "could not write {}, which {} links to: {e}. If a tool such as home-manager manages it, add the hook there",
                    real.display(),
                    self.path.display()
                )
            }
        })
    }
}

/// The indentation a JSON file uses: that of its first indented line.
fn indent_of(text: &str) -> &str {
    text.lines()
        .skip(1)
        .map(|l| &l[..l.len() - l.trim_start().len()])
        .find(|w| !w.is_empty())
        .unwrap_or("  ")
}

/// What Codex still needs before it runs a hook it has not seen.
const CODEX_TRUST: &str = "Codex runs it once you trust it in /hooks";

/// Where a provider's hook stands, for `agnt doctor`.
pub fn describe_state(provider: Provider) -> String {
    let Some(path) = settings_file(provider) else {
        return "unknown (no home directory)".to_string();
    };
    if let Some(config) = inline_in_codex_config(provider) {
        return format!("in {}", config.display());
    }
    let found = match SettingsFile::load(&path) {
        Ok(f) => agnt_hooks(&f.value, provider),
        Err(e) => return format!("✗ {e}"),
    };
    let trust = match provider {
        Provider::Codex => format!("; {CODEX_TRUST}"),
        Provider::Claude => String::new(),
    };
    match (working(&found, provider), found.first()) {
        (Some(cmd), _) => format!("installed in {} (`{cmd}`{trust})", path.display()),
        (None, Some(cmd)) => format!(
            "✗ `{cmd}` in {} runs an agnt that is gone; `agnt hook install` points it at this one",
            path.display()
        ),
        (None, None) => "not installed (`agnt hook install` adds it)".to_string(),
    }
}

/// Codex also takes hooks written inline in its `config.toml`, as
/// `command = "..."` lines. agnt does not edit that file, but a hook found
/// there must not be added twice.
fn inline_in_codex_config(provider: Provider) -> Option<PathBuf> {
    if provider != Provider::Codex {
        return None;
    }
    let config = codex::default_codex_home()?.join("config.toml");
    let text = std::fs::read_to_string(&config).ok()?;
    has_inline_hook(&text).then_some(config)
}

fn has_inline_hook(toml: &str) -> bool {
    toml.lines().any(|line| {
        let line = line.trim_start();
        let Some(value) = line
            .strip_prefix("command")
            .map(str::trim_start)
            .and_then(|r| r.strip_prefix('='))
        else {
            return false;
        };
        // A `#` inside a quoted command is rare enough to ignore.
        let value = value.split('#').next().unwrap_or_default();
        is_agnt_hook(
            value.trim().trim_matches(|c| c == '"' || c == '\''),
            Provider::Codex,
        )
    })
}

/// Whether root is about to write a settings file (or, for a new one, into
/// a directory) that another user owns: the file would end up root's, and
/// the tool could no longer write its own settings.
#[cfg(unix)]
fn someone_elses(path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    crate::approval::uid() == 0
        && path
            .ancestors()
            .find_map(|p| std::fs::metadata(p).ok())
            .is_some_and(|m| m.uid() != 0)
}

#[cfg(not(unix))]
fn someone_elses(_path: &Path) -> bool {
    false
}

/// The providers to act on: those named, or else every one this machine
/// has, by its settings directory or its program on `PATH`. The others are
/// said aloud, so a missing tool is not mistaken for a done one.
fn chosen(named: &[Provider]) -> Vec<Provider> {
    if !named.is_empty() {
        return Provider::ALL.into_iter().filter(|p| named.contains(p)).collect();
    }
    let (found, missing): (Vec<Provider>, Vec<Provider>) = Provider::ALL.into_iter().partition(|&p| {
        let home = settings_file(p).and_then(|f| f.parent().map(Path::is_dir));
        let binary = match p {
            Provider::Claude => claude::BINARY,
            Provider::Codex => codex::BINARY,
        };
        home == Some(true) || find_in_path(binary).is_some()
    });
    for p in missing {
        println!(
            "{}: not found here, skipped (`agnt hook install {}` adds it anyway)",
            tool_name(p),
            p.as_str()
        );
    }
    found
}

/// `agnt hook install`: make sure each tool's user settings run the hook.
pub fn install(named: &[Provider]) -> ExitCode {
    let providers = chosen(named);
    if providers.is_empty() {
        return ExitCode::FAILURE;
    }
    let mut failed = false;
    let mut changed = false;
    for provider in providers {
        let name = tool_name(provider);
        let Some(path) = settings_file(provider) else {
            eprintln!("{name}: no home directory to find its settings in");
            failed = true;
            continue;
        };
        if let Some(config) = inline_in_codex_config(provider) {
            println!("{name}: already in {}", config.display());
            continue;
        }
        if someone_elses(&path) {
            eprintln!(
                "{name}: {} belongs to another user; run this as that user, not with sudo, so the file stays theirs",
                path.display()
            );
            failed = true;
            continue;
        }
        let command = match hook_command(provider) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("{name}: {e}");
                failed = true;
                continue;
            }
        };
        let result = SettingsFile::load(&path).and_then(|mut file| {
            let change = install_into(&mut file.value, provider, &command)
                .map_err(|why| format!("{} was left as it is: {why}", path.display()))?;
            if !matches!(change, Change::Present(_)) {
                file.save()?;
            }
            Ok((change, file))
        });
        let file = match result {
            Ok((Change::Present(found), file)) => {
                println!("{name}: already in {} (`{found}`)", path.display());
                file
            }
            Ok((change, file)) => {
                changed = true;
                match change {
                    Change::Replaced { was } => println!(
                        "{name}: `{was}` ran an agnt that is gone; replaced it with `{command}` in {}",
                        path.display()
                    ),
                    _ => println!("{name}: added `{command}` to {}", path.display()),
                }
                if !command.starts_with("agnt ") {
                    println!(
                        "  It names this agnt by its path, since `agnt` on PATH is another one or none. If that path goes away, run `agnt hook install` again."
                    );
                }
                if provider == Provider::Codex {
                    println!("  {CODEX_TRUST}: open /hooks in Codex and trust this hook.");
                }
                file
            }
            Err(e) => {
                failed = true;
                eprintln!("{name}: {e}");
                eprintln!("  Add this to {} yourself:", path.display());
                for line in snippet(&command).lines() {
                    eprintln!("  {line}");
                }
                continue;
            }
        };
        if provider == Provider::Claude
            && file.value.get("disableAllHooks").and_then(Value::as_bool) == Some(true)
        {
            println!(
                "  `disableAllHooks` is on in this file, so Claude Code runs no hooks until you turn it off."
            );
        }
    }
    if changed {
        println!(
            "Permission requests now show in the agnt list while it is open. `agnt hook uninstall` takes the hook out."
        );
    }
    if failed {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

/// `agnt hook uninstall`: take agnt's hook out of each tool's user settings.
pub fn uninstall(named: &[Provider]) -> ExitCode {
    let providers = if named.is_empty() {
        Provider::ALL.to_vec()
    } else {
        chosen(named)
    };
    let mut failed = false;
    for provider in providers {
        let name = tool_name(provider);
        let Some(path) = settings_file(provider) else {
            continue;
        };
        if let Some(config) = inline_in_codex_config(provider) {
            println!(
                "{name}: the hook is also in {}; agnt does not edit that file, so take it out there",
                config.display()
            );
        }
        let result = SettingsFile::load(&path).and_then(|mut file| {
            let removed = remove(&mut file.value, provider);
            if removed > 0 {
                file.save()?;
            }
            Ok(removed)
        });
        match result {
            Ok(0) => println!("{name}: no agnt hook in {}", path.display()),
            Ok(_) => println!("{name}: took the agnt hook out of {}", path.display()),
            Err(e) => {
                failed = true;
                eprintln!("{name}: {e}");
            }
        }
    }
    if failed {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CMD: &str = "agnt hook permission claude";

    /// An executable named `agnt`, and the hook line that runs it.
    fn fake_agnt() -> (tempfile::TempDir, String) {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("agnt");
        std::fs::write(&exe, "").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let line = format!(
            "{} hook permission claude",
            codex::shell_quote(&exe.to_string_lossy())
        );
        (dir, line)
    }

    #[test]
    fn recognises_agnt_by_any_path_and_wrapping() {
        for yes in [
            "agnt hook permission claude",
            "/nix/store/x-agnt/bin/agnt hook permission claude",
            "'/Users/a b/agnt' hook permission claude",
            "  agnt  hook permission claude ",
            "agnt hook permission claude 2>/dev/null",
            "env RUST_LOG=off agnt hook permission claude",
        ] {
            assert!(is_agnt_hook(yes, Provider::Claude), "{yes:?}");
        }
        for no in [
            "agnt hook permission codex",
            "hook permission claude",
            "other hook permission claude",
            "notagnt hook permission claude",
            "echo agnt hook",
        ] {
            assert!(!is_agnt_hook(no, Provider::Claude), "{no:?}");
        }
    }

    #[test]
    fn a_gone_agnt_is_told_from_one_that_runs() {
        assert!(program_gone("/nonexistent/bin/agnt"));
        assert!(program_gone("'/nonexistent/a b/agnt'"));
        // Not judged: the line starts with another program.
        assert!(!program_gone("env X=1 agnt"));
        let (_dir, mine) = fake_agnt();
        assert!(!program_gone(mine.split(' ').next().unwrap()));
    }

    #[test]
    fn adds_once_and_keeps_everything_else() {
        let mut root: Value = serde_json::from_str(
            r#"{"model":"opus","hooks":{"PreToolUse":[{"matcher":"Bash","hooks":[{"type":"command","command":"x"}]}],
                "PermissionRequest":[{"matcher":"Edit","hooks":[{"type":"command","command":"policy"}]}]},"env":{"A":"1"}}"#,
        )
        .unwrap();
        let before = root.clone();
        let (_dir, mine) = fake_agnt();
        assert_eq!(
            install_into(&mut root, Provider::Claude, &mine),
            Ok(Change::Added)
        );
        assert_eq!(
            install_into(&mut root, Provider::Claude, "/other/agnt hook permission claude"),
            Ok(Change::Present(mine.clone()))
        );
        let keys: Vec<&String> = root.as_object().unwrap().keys().collect();
        assert_eq!(keys, ["model", "hooks", "env"]);
        let groups = root["hooks"][EVENT].as_array().unwrap();
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0], before["hooks"][EVENT][0]);
        assert_eq!(groups[1]["hooks"][0]["command"], mine.as_str());
        assert_eq!(root["hooks"]["PreToolUse"], before["hooks"]["PreToolUse"]);

        assert_eq!(remove(&mut root, Provider::Claude), 1);
        assert_eq!(root, before);
    }

    #[test]
    fn a_hook_whose_agnt_is_gone_is_replaced() {
        let gone = "/nonexistent/agnt hook permission claude";
        let mut root = json!({"hooks": {EVENT: [{"hooks": [{"type": "command", "command": gone}]}]}});
        let (_dir, mine) = fake_agnt();
        assert_eq!(
            install_into(&mut root, Provider::Claude, &mine),
            Ok(Change::Replaced {
                was: gone.to_string()
            })
        );
        assert_eq!(agnt_hooks(&root, Provider::Claude), [mine]);
    }

    #[test]
    fn remove_takes_out_only_what_it_emptied() {
        let mut root = json!({});
        install_into(&mut root, Provider::Codex, "agnt hook permission codex").unwrap();
        assert_eq!(remove(&mut root, Provider::Codex), 1);
        assert_eq!(root, json!({}));
        // A group the user left empty stays; nothing of theirs goes.
        let mut theirs = json!({"hooks": {EVENT: [{"hooks": []}]}});
        assert_eq!(remove(&mut theirs, Provider::Codex), 0);
        assert_eq!(theirs, json!({"hooks": {EVENT: [{"hooks": []}]}}));
    }

    #[test]
    fn a_file_of_another_shape_is_refused() {
        for odd in [json!([]), json!({"hooks": []}), json!({"hooks": {EVENT: {}}})] {
            let mut root = odd.clone();
            assert!(install_into(&mut root, Provider::Claude, CMD).is_err(), "{odd}");
            assert_eq!(root, odd);
        }
    }

    #[test]
    fn layout_is_kept() {
        assert_eq!(indent_of("{\n    \"a\": 1\n}\n"), "    ");
        assert_eq!(indent_of("{\n\t\"a\": 1\n}"), "\t");
        assert_eq!(indent_of("{\"a\":1}"), "  ");

        let dir = tempfile::tempdir().unwrap();
        let empty = dir.path().join("empty.json");
        std::fs::write(&empty, "").unwrap();
        let mut file = SettingsFile::load(&empty).unwrap();
        install_into(&mut file.value, Provider::Claude, CMD).unwrap();
        file.save().unwrap();
        assert!(std::fs::read_to_string(&empty).unwrap().ends_with("}\n"));
    }

    #[test]
    fn inline_codex_hooks_are_found_only_in_a_command() {
        assert!(has_inline_hook(
            "[[hooks.PermissionRequest.hooks]]\ncommand = \"agnt hook permission codex\" # mine\n"
        ));
        assert!(!has_inline_hook("# command = \"agnt hook permission codex\"\n"));
        assert!(!has_inline_hook("note = \"see agnt hook permission codex\"\n"));
        assert!(!has_inline_hook("command = \"x\" # agnt hook permission codex\n"));
    }

    #[cfg(unix)]
    #[test]
    fn a_file_is_changed_in_place_through_its_link() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real.json");
        std::fs::write(&real, "{\n    \"z\": 1,\n    \"a\": [1, 2]\n}").unwrap();
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o644)).unwrap();
        let link = dir.path().join("settings.json");
        std::os::unix::fs::symlink(&real, &link).unwrap();

        let mut file = SettingsFile::load(&link).unwrap();
        install_into(&mut file.value, Provider::Claude, CMD).unwrap();
        file.save().unwrap();

        assert!(std::fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
        assert_eq!(
            std::fs::metadata(&real).unwrap().permissions().mode() & 0o777,
            0o644
        );
        let text = std::fs::read_to_string(&link).unwrap();
        assert!(text.starts_with("{\n    \"z\": 1,\n    \"a\": ["), "{text}");
        assert!(!text.ends_with('\n'));
        assert!(text.contains(CMD));
    }

    #[cfg(unix)]
    #[test]
    fn a_dangling_link_is_not_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("settings.json");
        std::os::unix::fs::symlink(dir.path().join("missing/target.json"), &link).unwrap();
        let mut file = SettingsFile::load(&link).unwrap();
        install_into(&mut file.value, Provider::Claude, CMD).unwrap();
        assert!(file.save().is_err());
        assert!(std::fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
    }

    #[cfg(unix)]
    #[test]
    fn a_binary_others_can_change_is_no_place_for_a_hook() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("agnt");
        std::fs::write(&exe, "").unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(unsafe_place(&exe), None);
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o777)).unwrap();
        assert!(unsafe_place(&exe).is_some());
    }

    #[test]
    fn unreadable_json_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        std::fs::write(&path, "{ // comment\n}").unwrap();
        assert!(SettingsFile::load(&path).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{ // comment\n}");
    }
}
