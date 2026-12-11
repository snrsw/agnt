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
use crate::providers::process::find_in_path;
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
/// runs the agnt that installed it.
pub fn hook_command(provider: Provider) -> String {
    let this = std::env::current_exe().ok().and_then(|p| p.canonicalize().ok());
    let on_path = find_in_path("agnt").and_then(|p| p.canonicalize().ok());
    let program = match this {
        Some(exe) if on_path.as_ref() != Some(&exe) => codex::shell_quote(&exe.to_string_lossy()),
        _ => "agnt".to_string(),
    };
    format!("{program} hook permission {}", provider.as_str())
}

/// Whether a hook line runs agnt's permission hook for `provider`, by
/// whatever path to agnt it names.
pub fn is_agnt_hook(command: &str, provider: Provider) -> bool {
    let words: Vec<&str> = command.split_whitespace().collect();
    let Some(split) = words.len().checked_sub(3).filter(|&n| n > 0) else {
        return false;
    };
    if words[split..] != ["hook", "permission", provider.as_str()] {
        return false;
    }
    let program = words[..split].join(" ");
    let program = program.trim_matches(|c| c == '\'' || c == '"');
    program.rsplit('/').next() == Some("agnt")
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

/// Add a `PermissionRequest` entry running `command`, unless one for
/// `provider` is there already. Says whether it added one; a file whose
/// shape is not the tool's is refused rather than reshaped.
fn add(root: &mut Value, provider: Provider, command: &str) -> Result<bool, String> {
    if !agnt_hooks(root, provider).is_empty() {
        return Ok(false);
    }
    let file = root.as_object_mut().ok_or("the file is not a JSON object")?;
    let hooks = file
        .entry("hooks")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or("its `hooks` is not an object")?;
    let groups = hooks
        .entry(EVENT)
        .or_insert_with(|| json!([]))
        .as_array_mut()
        .ok_or("its `hooks.PermissionRequest` is not a list")?;
    groups.push(json!({ "hooks": [{ "type": "command", "command": command }] }));
    Ok(true)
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
    let mut root = json!({});
    let _ = add(&mut root, Provider::Claude, command);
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

    /// Write the value back where the file really is (through a link), with
    /// the file's own indentation and permissions.
    fn save(&self) -> Result<(), String> {
        let real = self.path.canonicalize().unwrap_or_else(|_| self.path.clone());
        let indent = self.text.as_deref().map(indent_of).unwrap_or("  ");
        let mut bytes = Vec::new();
        let formatter = serde_json::ser::PrettyFormatter::with_indent(indent.as_bytes());
        let mut ser = serde_json::Serializer::with_formatter(&mut bytes, formatter);
        serde::Serialize::serialize(&self.value, &mut ser).map_err(|e| e.to_string())?;
        if self.text.as_deref().is_none_or(|t| t.ends_with('\n')) {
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

/// Where a provider's hook stands, for `agnt doctor`.
pub fn describe_state(provider: Provider) -> String {
    let Some(path) = settings_file(provider) else {
        return "unknown (no home directory)".to_string();
    };
    if let Some(note) = inline_in_codex_config(provider) {
        return note;
    }
    match SettingsFile::load(&path) {
        Ok(f) => match agnt_hooks(&f.value, provider).first() {
            Some(cmd) => format!("installed in {} (`{cmd}`)", path.display()),
            None => "not installed (`agnt hook install` adds it)".to_string(),
        },
        Err(e) => format!("✗ {e}"),
    }
}

/// Codex also takes hooks written inline in its `config.toml`. agnt does
/// not edit that file, but a hook found there must not be added twice.
fn inline_in_codex_config(provider: Provider) -> Option<String> {
    if provider != Provider::Codex {
        return None;
    }
    let config = codex::default_codex_home()?.join("config.toml");
    let text = std::fs::read_to_string(&config).ok()?;
    text.lines()
        .any(|l| !l.trim_start().starts_with('#') && l.contains("hook permission codex"))
        .then(|| format!("installed in {}", config.display()))
}

/// The providers to act on: those named, or else every one this machine
/// has, by its settings directory or its program on `PATH`. The others are
/// said aloud, so a missing tool is not mistaken for a done one.
fn chosen(named: &[Provider]) -> Vec<Provider> {
    if !named.is_empty() {
        let mut list = named.to_vec();
        list.dedup();
        return list;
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

/// `agnt hook install`: add the hook to each tool's user settings.
pub fn install(named: &[Provider]) -> ExitCode {
    let providers = chosen(named);
    if providers.is_empty() {
        return ExitCode::FAILURE;
    }
    let mut failed = false;
    let mut added_any = false;
    for provider in providers {
        let name = tool_name(provider);
        let Some(path) = settings_file(provider) else {
            eprintln!("{name}: no home directory to find its settings in");
            failed = true;
            continue;
        };
        if let Some(note) = inline_in_codex_config(provider) {
            println!("{name}: already {note}");
            continue;
        }
        let command = hook_command(provider);
        let result = SettingsFile::load(&path).and_then(|mut file| {
            let added = add(&mut file.value, provider, &command)
                .map_err(|why| format!("{} was left as it is: {why}", path.display()))?;
            if added {
                file.save()?;
            }
            Ok((added, file))
        });
        match result {
            Ok((true, file)) => {
                added_any = true;
                println!("{name}: added `{command}` to {}", path.display());
                if !command.starts_with("agnt ") {
                    println!(
                        "  It names this agnt by its path, since `agnt` on PATH is another one or none."
                    );
                }
                after_install(provider, &file.value);
            }
            Ok((false, file)) => {
                let found = agnt_hooks(&file.value, provider).join("`, `");
                println!("{name}: already in {} (`{found}`)", path.display());
                after_install(provider, &file.value);
            }
            Err(e) => {
                failed = true;
                eprintln!("{name}: {e}");
                eprintln!("  Add this to {} yourself:", path.display());
                for line in snippet(&command).lines() {
                    eprintln!("  {line}");
                }
            }
        }
    }
    if added_any {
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

/// What the user still has to know or do once the hook is in the file.
fn after_install(provider: Provider, file: &Value) {
    match provider {
        Provider::Codex => {
            println!(
                "  Codex runs a new hook only once you trust it: open /hooks in Codex and trust this one."
            )
        }
        Provider::Claude => {
            if file.get("disableAllHooks").and_then(Value::as_bool) == Some(true) {
                println!(
                    "  `disableAllHooks` is on in this file, so Claude Code runs no hooks until you turn it off."
                );
            }
        }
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
        if let Some(note) = inline_in_codex_config(provider) {
            println!("{name}: {note}; agnt does not edit that file, so take it out there");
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

    #[test]
    fn recognises_agnt_by_any_path() {
        for yes in [
            "agnt hook permission claude",
            "/nix/store/x-agnt/bin/agnt hook permission claude",
            "'/Users/a b/agnt' hook permission claude",
            "  agnt  hook permission claude ",
        ] {
            assert!(is_agnt_hook(yes, Provider::Claude), "{yes:?}");
        }
        for no in [
            "agnt hook permission codex",
            "hook permission claude",
            "other hook permission claude",
            "agnt hook permission claude --x",
            "notagnt hook permission claude",
        ] {
            assert!(!is_agnt_hook(no, Provider::Claude), "{no:?}");
        }
    }

    #[test]
    fn adds_once_and_keeps_everything_else() {
        let mut root: Value = serde_json::from_str(
            r#"{"model":"opus","hooks":{"PreToolUse":[{"matcher":"Bash","hooks":[{"type":"command","command":"x"}]}],
                "PermissionRequest":[{"matcher":"Edit","hooks":[{"type":"command","command":"policy"}]}]},"env":{"A":"1"}}"#,
        )
        .unwrap();
        let before = root.clone();
        assert_eq!(add(&mut root, Provider::Claude, CMD), Ok(true));
        assert_eq!(
            add(&mut root, Provider::Claude, "/other/agnt hook permission claude"),
            Ok(false)
        );
        let keys: Vec<&String> = root.as_object().unwrap().keys().collect();
        assert_eq!(keys, ["model", "hooks", "env"]);
        let groups = root["hooks"][EVENT].as_array().unwrap();
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0], before["hooks"][EVENT][0]);
        assert_eq!(groups[1]["hooks"][0]["command"], CMD);
        assert_eq!(root["hooks"]["PreToolUse"], before["hooks"]["PreToolUse"]);

        assert_eq!(remove(&mut root, Provider::Claude), 1);
        assert_eq!(root, before);
    }

    #[test]
    fn remove_takes_out_only_what_it_emptied() {
        let mut root = json!({});
        add(&mut root, Provider::Codex, "agnt hook permission codex").unwrap();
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
            assert!(add(&mut root, Provider::Claude, CMD).is_err(), "{odd}");
            assert_eq!(root, odd);
        }
    }

    #[test]
    fn indentation_is_kept() {
        assert_eq!(indent_of("{\n    \"a\": 1\n}\n"), "    ");
        assert_eq!(indent_of("{\n\t\"a\": 1\n}"), "\t");
        assert_eq!(indent_of("{\"a\":1}"), "  ");
    }

    #[test]
    fn a_file_is_changed_in_place_through_its_link() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real.json");
        std::fs::write(&real, "{\n    \"z\": 1,\n    \"a\": [1, 2]\n}").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o644)).unwrap();
        }
        let link = dir.path().join("settings.json");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&real, &link).unwrap();
        #[cfg(not(unix))]
        std::fs::copy(&real, &link).unwrap();

        let mut file = SettingsFile::load(&link).unwrap();
        assert!(add(&mut file.value, Provider::Claude, CMD).unwrap());
        file.save().unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert!(std::fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
            assert_eq!(
                std::fs::metadata(&real).unwrap().permissions().mode() & 0o777,
                0o644
            );
        }
        let text = std::fs::read_to_string(&link).unwrap();
        assert!(text.starts_with("{\n    \"z\": 1,\n    \"a\": ["), "{text}");
        assert!(!text.ends_with('\n'));
        assert!(text.contains(CMD));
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
