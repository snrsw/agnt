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
use crate::providers::process::{find_in_absolute_path, find_in_path, is_executable};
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
fn settings_file(provider: Provider) -> Option<PathBuf> {
    match provider {
        Provider::Claude => crate::transcript::default_claude_home().map(|h| h.join("settings.json")),
        Provider::Codex => codex::default_codex_home().map(|h| h.join("hooks.json")),
    }
}

/// The hook line as the tool will run it. Plain `agnt` keeps working
/// across upgrades and through a wrapper script, so it is used when the
/// `agnt` on `PATH` is the one running and nothing ahead of it on `PATH`
/// could stand in for it; otherwise the line names the binary's full path.
/// Either way the binary is refused where someone else could swap it,
/// since the tool runs it on every permission prompt.
fn hook_command(provider: Provider) -> Result<String, String> {
    let found = find_in_absolute_path("agnt");
    let on_path = found.as_ref().and_then(|p| p.canonicalize().ok());
    let this = std::env::current_exe().ok().and_then(|p| p.canonicalize().ok());
    let (binary, full_path) = match (this, found) {
        (Some(exe), _) if exe.file_name() == Some("agnt".as_ref()) && on_path.as_ref() != Some(&exe) => (exe, true),
        (_, Some(found)) => {
            let full_path = shadowed(&found);
            (found, full_path)
        }
        (_, None) => return Err("there is no `agnt` on your PATH for the hook to run.\n  Put agnt on your PATH and run this again".to_string()),
    };
    // From where PATH finds it, so every link on the way is judged too.
    if let Some((place, why)) = unsafe_place(&binary) {
        let hint = if why == CHANGEABLE {
            " (`chmod go-w` makes a directory of yours one)"
        } else {
            ""
        };
        return Err(format!(
            "the hook would run {} on every permission prompt, and {} is {why}.\n  Put agnt in a directory only you can change{hint}, such as ~/.local/bin, and run this again",
            binary.display(),
            place.display()
        ));
    }
    let program = match full_path {
        false => "agnt".to_string(),
        true => binary
            .to_str()
            .map(codex::shell_quote)
            .ok_or("agnt's path is not UTF-8, so no hook line can name it")?,
    };
    Ok(format!("{program} hook permission {}", provider.as_str()))
}

/// Whether plain `agnt` could find another file before `found`: through a
/// `PATH` entry ahead of it that is relative (the project the tool runs in)
/// or that others could fill.
fn shadowed(found: &Path) -> bool {
    let Some(path) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path)
        .take_while(|d| Some(d.as_path()) != found.parent())
        .any(|d| {
            let there = d.ancestors().find(|a| a.symlink_metadata().is_ok());
            !d.is_absolute() || there.is_none_or(|a| unsafe_place(a).is_some())
        })
}

const CHANGEABLE: &str = "changeable by other users or your group";

/// Where someone else could swap the binary at `path`, and why: a file,
/// link or directory on the way to it that another user owns or that
/// others may change. Links are followed a step at a time, so each place
/// they pass through is judged. A sticky directory anyone may write
/// (`/tmp`) is refused, since once the file is gone anyone may put one
/// there; one only root and a group may write (the Nix store) is not.
#[cfg(unix)]
fn unsafe_place(path: &Path) -> Option<(PathBuf, &'static str)> {
    use std::os::unix::fs::MetadataExt;
    use std::path::Component;
    type Found = (PathBuf, &'static str);
    fn judge(path: &Path) -> Result<std::fs::Metadata, Found> {
        let meta = std::fs::symlink_metadata(path).map_err(|_| (path.into(), "a place agnt cannot check"))?;
        let me = crate::approval::uid();
        if meta.uid() != me && meta.uid() != 0 {
            return Err((path.into(), "owned by another user"));
        }
        // A link's own mode means nothing; the directory holding it decides.
        let mode = if meta.file_type().is_symlink() {
            0
        } else {
            meta.mode()
        };
        let store = meta.is_dir() && mode & 0o1000 != 0 && mode & 0o002 == 0 && meta.uid() == 0;
        if mode & 0o022 != 0 && !store {
            return Err((path.into(), CHANGEABLE));
        }
        Ok(meta)
    }
    fn walk(path: &Path, hops: &mut u8) -> Result<PathBuf, Found> {
        let mut at = PathBuf::from("/");
        judge(&at)?;
        for part in path.components() {
            match part {
                Component::Normal(name) => {
                    let next = at.join(name);
                    if !judge(&next)?.file_type().is_symlink() {
                        at = next;
                        continue;
                    }
                    *hops += 1;
                    let target = std::fs::read_link(&next).ok().filter(|_| *hops <= 40);
                    let target = target.ok_or((next, "a place agnt cannot check"))?;
                    at = walk(&at.join(target), hops)?;
                }
                Component::ParentDir => {
                    at.pop();
                }
                _ => {}
            }
        }
        Ok(at)
    }
    walk(path, &mut 0).err()
}

#[cfg(not(unix))]
fn unsafe_place(_path: &Path) -> Option<(PathBuf, &'static str)> {
    None
}

/// How a hook line runs agnt's permission hook for `provider`, if it does:
/// the agnt it names (plain `agnt` or a path to a file of that name), first
/// on the line, and whether the line is that alone, the form agnt writes.
/// Only such a line is agnt's to take out; one with more on it (a
/// redirection, say) is the user's.
fn agnt_line(command: &str, provider: Provider) -> Option<(String, bool)> {
    let mut words = shell_words::split(command).ok()?;
    let ours = words.len() >= 4
        && words[0].rsplit('/').next() == Some("agnt")
        && words[1..4] == ["hook", "permission", provider.as_str()];
    ours.then(|| {
        let alone = words.len() == 4;
        (words.swap_remove(0), alone)
    })
}

/// Whether a hook line names an agnt that is surely gone: an absolute path
/// that is no longer an executable file (a build directory cleaned, a store
/// path collected). A path the shell expands (`$HOME/...`) or finds later
/// (plain `agnt`) is not judged.
fn is_gone_hook(command: &str, provider: Provider) -> bool {
    agnt_line(command, provider).is_some_and(|(agnt, _)| {
        agnt.starts_with('/') && !agnt.contains(['$', '`']) && !is_executable(Path::new(&agnt))
    })
}

/// Every hook entry (`{"type": "command", "command": ...}`) under
/// `PermissionRequest`, where the file has that shape.
fn entries(root: &Value) -> impl Iterator<Item = &Value> {
    root.get("hooks")
        .and_then(|h| h.get(EVENT))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|g| g.get("hooks").and_then(Value::as_array))
        .flatten()
}

fn command_of(entry: &Value) -> Option<&str> {
    entry.get("command").and_then(Value::as_str)
}

/// The hook lines in `root` that run agnt's hook for `provider`.
fn agnt_hooks(root: &Value, provider: Provider) -> Vec<String> {
    entries(root)
        .filter_map(command_of)
        .filter(|c| agnt_line(c, provider).is_some())
        .map(str::to_string)
        .collect()
}

/// What `install_into` did.
#[derive(Debug, PartialEq, Eq)]
enum Change {
    Added(String),
    /// The hook lines already there; nothing was changed.
    Present(Vec<String>),
}

/// Make sure `root` runs agnt's hook for `provider`: add it unless a line
/// already runs it. Nothing already there is changed or moved. A file whose
/// shape is not the tool's is refused rather than reshaped.
fn install_into(
    root: &mut Value,
    provider: Provider,
    command: impl FnOnce() -> Result<String, String>,
) -> Result<Change, String> {
    let found = agnt_hooks(root, provider);
    if !found.is_empty() {
        return Ok(Change::Present(found));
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
    let command = command()?;
    groups.push(json!({ "hooks": [{ "type": "command", "command": command }] }));
    Ok(Change::Added(command))
}

/// Take out every entry that is agnt's own hook line, then whatever that
/// left empty. Returns how many it took out.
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
            !command_of(h)
                .and_then(|c| agnt_line(c, provider))
                .is_some_and(|(_, alone)| alone)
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

/// A settings file as read: its text, if it had any, to keep its layout,
/// and its value.
struct SettingsFile {
    path: PathBuf,
    text: Option<String>,
    value: Value,
}

impl SettingsFile {
    fn load(path: &Path) -> Result<Self, String> {
        // A device or a pipe (a settings file linked to /dev/null, say) is
        // not a file to read or replace.
        if std::fs::metadata(path).is_ok_and(|m| !m.is_file()) {
            return Err(format!("{} is not a regular file; left as it is", path.display()));
        }
        let text = match std::fs::read_to_string(path) {
            Ok(t) => Some(t),
            Err(e) if e.kind() == ErrorKind::NotFound => None,
            Err(e) => return Err(format!("could not read {}: {e}", path.display())),
        };
        let text = text.filter(|t| !t.trim().is_empty());
        let value = match text.as_deref() {
            // A byte-order mark is not JSON, but some editors write one.
            Some(t) => serde_json::from_str(t.trim_start_matches('\u{feff}')).map_err(|e| {
                format!(
                    "{} is not JSON agnt can read ({e}); left as it is",
                    path.display()
                )
            })?,
            None => json!({}),
        };
        Ok(Self {
            path: path.to_path_buf(),
            text,
            value,
        })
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
        let indent = self.text.as_deref().map(indent_of).unwrap_or("  ");
        let mut bytes = Vec::new();
        let formatter = serde_json::ser::PrettyFormatter::with_indent(indent.as_bytes());
        let mut ser = serde_json::Serializer::with_formatter(&mut bytes, formatter);
        serde::Serialize::serialize(&self.value, &mut ser).map_err(|e| e.to_string())?;
        if self.text.as_deref().is_none_or(|t| t.ends_with('\n')) {
            bytes.push(b'\n');
        }
        let permissions = std::fs::metadata(&real).ok().map(|m| m.permissions());
        // A link into a store a tool such as home-manager writes is the
        // usual reason a settings file cannot be written.
        let fail = |why: &str| match link {
            false => format!("{} {why}", self.path.display()),
            true => format!(
                "{} links to {}, which {why}. If a tool such as home-manager makes it, make the change there",
                self.path.display(),
                real.display()
            ),
        };
        if permissions.as_ref().is_some_and(|p| p.readonly()) {
            return Err(fail("is read-only; left as it is"));
        }
        crate::storage::atomic::write_atomic_with(&real, &bytes, permissions).map_err(|e| {
            // The reason alone: the path in the error may be a temporary
            // file that was never made.
            let e = match e {
                crate::storage::StorageError::Io { source, .. } => source.to_string(),
                e => e.to_string(),
            };
            fail(&format!("could not be written: {e}"))
        })
    }
}

/// The indentation a JSON file uses: that of its first indented line.
fn indent_of(text: &str) -> &str {
    text.lines()
        .skip(1)
        .filter(|l| !l.trim().is_empty())
        .map(|l| &l[..l.len() - l.trim_start().len()])
        .find(|w| !w.is_empty())
        .unwrap_or("  ")
}

/// Codex's step before it runs a hook it has not seen.
const CODEX_TRUST: &str = "open /hooks in Codex and trust it, if you have not";

/// Where a provider's hook stands, for `agnt doctor`.
pub fn describe_state(provider: Provider) -> String {
    let Some(path) = settings_file(provider) else {
        return "unknown (no home directory)".to_string();
    };
    if let Some(config) = inline_in_codex_config(provider) {
        return format!("in {} ({CODEX_TRUST})", config.display());
    }
    let file = match SettingsFile::load(&path) {
        Ok(f) => f.value,
        Err(e) => return format!("✗ {}", e.trim_end_matches("; left as it is")),
    };
    let p = provider.as_str();
    let found = agnt_hooks(&file, provider);
    let note = match provider {
        _ if file.get("disableAllHooks") == Some(&Value::Bool(true)) => "; but `disableAllHooks` is on there",
        Provider::Codex => "; Codex runs it once you trust it in /hooks",
        Provider::Claude => "",
    };
    match working(&found, &path, provider) {
        Err(e) => format!("✗ {e}"),
        Ok(Some(cmd)) => format!("installed in {} (`{cmd}`){note}", path.display()),
        Ok(None) => format!("not installed (`agnt hook install {p}` adds it)"),
    }
}

/// The first of agnt's hook lines found in `path`, or why it does not run:
/// a line naming an agnt that is no longer there. Uninstall takes out only a
/// line agnt wrote; one with more on it is the user's to change.
fn working<'a>(found: &'a [String], path: &Path, provider: Provider) -> Result<Option<&'a String>, String> {
    let Some(command) = found.iter().find(|c| is_gone_hook(c, provider)) else {
        return Ok(found.first());
    };
    let p = provider.as_str();
    let fix = match agnt_line(command, provider) {
        Some((_, true)) => {
            format!("run `agnt hook uninstall {p}`, then `agnt hook install {p}`, to replace it")
        }
        _ => "change it there".to_string(),
    };
    Err(format!(
        "`{command}` in {} names an agnt that is no longer there; {fix}",
        path.display()
    ))
}

/// Codex also takes hooks written in its `config.toml`. agnt does not edit
/// that file, but a hook found there must not be added twice.
fn inline_in_codex_config(provider: Provider) -> Option<PathBuf> {
    if provider != Provider::Codex {
        return None;
    }
    let config = codex::default_codex_home()?.join("config.toml");
    let text = std::fs::read_to_string(&config).ok()?;
    has_inline_hook(&text).then_some(config)
}

/// Whether a line not commented out mentions agnt's Codex hook. Rough,
/// but it only keeps `install` from adding a second hook.
fn has_inline_hook(toml: &str) -> bool {
    toml.lines()
        .any(|l| !l.trim_start().starts_with('#') && l.contains("agnt hook permission codex"))
}

/// Whether root is about to write among another user's settings: the file
/// or the directory it is or would be in (the first two places that exist,
/// going up) is theirs. The file would end up root's, and the tool could no
/// longer write its own settings.
#[cfg(unix)]
fn someone_elses(path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    crate::approval::uid() == 0
        && path
            .ancestors()
            .filter_map(|p| std::fs::metadata(p).ok())
            .take(2)
            .any(|m| m.uid() != 0)
}

#[cfg(not(unix))]
fn someone_elses(_path: &Path) -> bool {
    false
}

/// The providers to act on: those named, or else every one this machine
/// has, by its settings directory or its program on `PATH`; then those left
/// out.
fn chosen(named: &[Provider]) -> (Vec<Provider>, Vec<Provider>) {
    if !named.is_empty() {
        return Provider::ALL.into_iter().partition(|p| named.contains(p));
    }
    Provider::ALL.into_iter().partition(|&p| {
        let home = settings_file(p).and_then(|f| f.parent().map(Path::is_dir));
        let binary = match p {
            Provider::Claude => claude::BINARY,
            Provider::Codex => codex::BINARY,
        };
        home == Some(true) || find_in_path(binary).is_some()
    })
}

/// Run `act` for each tool, with its name and settings file, printing what
/// fails; the exit code says whether anything did.
fn each_tool(
    providers: Vec<Provider>,
    mut act: impl FnMut(Provider, &str, &Path) -> Result<(), String>,
) -> ExitCode {
    let mut failed = false;
    for provider in providers {
        let name = tool_name(provider);
        let result = match settings_file(provider) {
            None => Err("no home directory to find its settings in".to_string()),
            Some(path) if someone_elses(&path) => Err(format!(
                "you are root, and {} is among another user's settings; run this as that user, not with sudo, so the file stays theirs",
                path.display()
            )),
            Some(path) => act(provider, name, &path),
        };
        if let Err(e) = result {
            failed = true;
            eprintln!("{name}: {e}");
        }
    }
    if failed {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

/// `agnt hook install`: make sure each tool's user settings run the hook.
pub fn install(named: &[Provider]) -> ExitCode {
    let (providers, missing) = chosen(named);
    if named.is_empty() {
        // Said aloud, so a tool that is not here is not taken for one done.
        for p in missing {
            println!(
                "{}: not found here, skipped (`agnt hook install {}` adds it anyway)",
                tool_name(p),
                p.as_str()
            );
        }
    }
    if providers.is_empty() {
        eprintln!("Neither Claude Code nor Codex was found; name one to add the hook anyway.");
        return ExitCode::FAILURE;
    }
    let mut changed = false;
    let code = each_tool(providers, |provider, name, path| {
        if let Some(config) = inline_in_codex_config(provider) {
            println!("{name}: already in {} ({CODEX_TRUST})", config.display());
            return Ok(());
        }
        let mut file = SettingsFile::load(path)?;
        // The hook line is worked out only when there is something to write,
        // so a working hook is reported as such wherever this agnt runs from.
        let change = install_into(&mut file.value, provider, || hook_command(provider))
            .map_err(|why| format!("{} was not changed: {why}", path.display()))?;
        let command = match change {
            Change::Present(found) => {
                if let Some(line) = working(&found, path, provider)? {
                    println!("{name}: already in {} (`{line}`)", path.display());
                }
                return Ok(());
            }
            Change::Added(command) => command,
        };
        file.save().map_err(|e| {
            format!(
                "{e}\n  The lines to add:\n  {}",
                snippet(&command).replace('\n', "\n  ")
            )
        })?;
        changed = true;
        println!("{name}: added `{command}` to {}", path.display());
        if !command.starts_with("agnt ") {
            println!("  It names agnt by its full path, since plain `agnt` might not run this one.");
        }
        if file.value.get("disableAllHooks") == Some(&Value::Bool(true)) {
            println!(
                "  `disableAllHooks` is on in {}, so no hook runs until you turn it off.",
                path.display()
            );
        }
        if provider == Provider::Codex {
            println!("  To have Codex run it, {CODEX_TRUST}.");
        }
        Ok(())
    });
    if changed {
        println!(
            "Sessions started from now on send their permission requests to the agnt list while it is open. `agnt hook uninstall` takes the hook out."
        );
    }
    code
}

/// `agnt hook uninstall`: take agnt's hook out of each tool's user settings.
/// It fails where the hook still runs, from a line agnt leaves to the user.
pub fn uninstall(named: &[Provider]) -> ExitCode {
    let providers = chosen(named).0;
    if providers.is_empty() {
        println!("Neither Claude Code nor Codex was found, so there is nothing to take out.");
    }
    each_tool(providers, |provider, name, path| {
        let mut file = SettingsFile::load(path)?;
        let removed = remove(&mut file.value, provider);
        if removed > 0 {
            file.save()?;
            println!("{name}: took the agnt hook out of {}", path.display());
        }
        let mut left: Vec<String> = agnt_hooks(&file.value, provider)
            .into_iter()
            .map(|line| format!("`{line}` in {}", path.display()))
            .collect();
        left.extend(inline_in_codex_config(provider).map(|c| format!("a `command` in {}", c.display())));
        if left.is_empty() {
            if removed == 0 {
                println!("{name}: no agnt hook in {}, nothing to take out", path.display());
            }
            return Ok(());
        }
        // Lines with more on them, and config.toml, are the user's to edit.
        Err(format!(
            "the hook still runs from {}; take it out there",
            left.join(" and ")
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const CMD: &str = "agnt hook permission claude";

    /// `install_into` with a hook line already worked out.
    fn is_agnt_hook(command: &str, provider: Provider) -> bool {
        agnt_line(command, provider).is_some()
    }

    fn put(root: &mut Value, provider: Provider, command: &str) -> Result<Change, String> {
        install_into(root, provider, || Ok(command.to_string()))
    }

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
        ] {
            assert!(is_agnt_hook(yes, Provider::Claude), "{yes:?}");
        }
        for no in [
            "agnt hook permission codex",
            "hook permission claude",
            "other hook permission claude",
            "notagnt hook permission claude",
            "echo agnt hook",
            "echo agnt hook permission claude",
            "my-logger && agnt hook permission claude",
            // agnt must come first; a line wrapped another way is the user's.
            "env RUST_LOG=off agnt hook permission claude",
        ] {
            assert!(!is_agnt_hook(no, Provider::Claude), "{no:?}");
        }
    }

    #[test]
    fn a_gone_agnt_is_told_from_one_that_runs() {
        let gone = |line: &str| is_gone_hook(line, Provider::Claude);
        assert!(gone("/nonexistent/bin/agnt hook permission claude"));
        assert!(gone("'/nonexistent/a b/agnt' hook permission claude"));
        // The shell finds these when it runs the line; agnt cannot judge.
        assert!(!gone("\"$HOME\"/bin/agnt hook permission claude"));
        assert!(!gone("~/bin/agnt hook permission claude"));
        assert!(!gone("agnt hook permission claude"));
        let (_dir, mine) = fake_agnt();
        assert!(!gone(&mine));
    }

    #[test]
    fn a_path_agnt_quoted_reads_back_as_itself() {
        for path in ["/tmp/o'b/agnt", "/tmp/a  b/agnt", "/tmp/a\\b/agnt", "/x/agnt"] {
            let line = format!("{} hook permission claude", codex::shell_quote(path));
            assert_eq!(
                agnt_line(&line, Provider::Claude),
                Some((path.to_string(), true)),
                "{line}"
            );
        }
    }

    #[test]
    fn a_hook_already_there_is_left_as_it_is() {
        let gone = "/gone/agnt hook permission claude".to_string();
        let mut root = json!({"hooks": {EVENT: [
            {"matcher": "Bash", "hooks": [{"type": "command", "command": gone.clone(), "timeout": 120}]}
        ]}});
        let before = root.clone();
        assert_eq!(
            put(&mut root, Provider::Claude, CMD),
            Ok(Change::Present(vec![gone.clone()]))
        );
        assert_eq!(root, before);
        assert!(is_gone_hook(&gone, Provider::Claude));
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
            put(&mut root, Provider::Claude, &mine),
            Ok(Change::Added(mine.clone()))
        );
        assert_eq!(
            put(&mut root, Provider::Claude, "/other/agnt hook permission claude"),
            Ok(Change::Present(vec![mine.clone()]))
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
    fn remove_takes_out_only_what_it_emptied() {
        let mut root = json!({});
        put(&mut root, Provider::Codex, "agnt hook permission codex").unwrap();
        assert_eq!(remove(&mut root, Provider::Codex), 1);
        assert_eq!(root, json!({}));
        // A group the user left empty stays; nothing of theirs goes.
        let mut theirs = json!({"hooks": {EVENT: [{"hooks": []}]}});
        assert_eq!(remove(&mut theirs, Provider::Codex), 0);
        assert_eq!(theirs, json!({"hooks": {EVENT: [{"hooks": []}]}}));
        // A line that runs more than agnt is the user's own.
        let line = "agnt hook permission codex 2>>/tmp/agnt.log";
        let mut theirs = json!({"hooks": {EVENT: [{"hooks": [{"type": "command", "command": line}]}]}});
        let before = theirs.clone();
        assert_eq!(remove(&mut theirs, Provider::Codex), 0);
        assert_eq!(theirs, before);
        assert_eq!(agnt_hooks(&theirs, Provider::Codex), [line]);
    }

    #[test]
    fn a_file_of_another_shape_is_refused() {
        for odd in [json!([]), json!({"hooks": []}), json!({"hooks": {EVENT: {}}})] {
            let mut root = odd.clone();
            assert!(put(&mut root, Provider::Claude, CMD).is_err(), "{odd}");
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
        put(&mut file.value, Provider::Claude, CMD).unwrap();
        file.save().unwrap();
        assert!(std::fs::read_to_string(&empty).unwrap().ends_with("}\n"));
    }

    #[test]
    fn hooks_in_codex_config_are_found() {
        assert!(has_inline_hook(
            "[[hooks.PermissionRequest.hooks]]\ncommand = \"agnt hook permission codex\" # mine\n"
        ));
        assert!(!has_inline_hook("# command = \"agnt hook permission codex\"\n"));
        assert!(has_inline_hook(
            "hooks = [{ type = \"command\", command = \"agnt hook permission codex\" }]\n"
        ));
        assert!(!has_inline_hook("command = \"agnt hook permission claude\"\n"));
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
        put(&mut file.value, Provider::Claude, CMD).unwrap();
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
        put(&mut file.value, Provider::Claude, CMD).unwrap();
        assert!(file.save().is_err());
        assert!(std::fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
    }

    #[cfg(unix)]
    #[test]
    fn a_binary_others_can_change_is_no_place_for_a_hook() {
        use std::os::unix::fs::PermissionsExt;
        // Under the build directory, whose own place may be fine or not.
        let target = Path::new(env!("CARGO_MANIFEST_DIR")).join("target");
        let dir = tempfile::tempdir_in(&target).unwrap();
        let exe = dir.path().join("agnt");
        std::fs::write(&exe, "").unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        if unsafe_place(&target).is_none() {
            assert_eq!(unsafe_place(&exe), None);
        }
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o777)).unwrap();
        assert!(unsafe_place(&exe).is_some());
        // Sticky does not help: once the file is gone, anyone may put one there.
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o1777)).unwrap();
        assert!(unsafe_place(&exe).is_some());
        // A sticky store only root and a group may write, as Nix's is.
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o1775)).unwrap();
        let root_owned = crate::approval::uid() == 0;
        if unsafe_place(&target).is_none() {
            assert_eq!(unsafe_place(&exe).is_none(), root_owned);
        }
        // A link others can replace is no better than the file itself.
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        let open = tempfile::tempdir_in(&target).unwrap();
        std::fs::set_permissions(open.path(), std::fs::Permissions::from_mode(0o777)).unwrap();
        let link = open.path().join("agnt");
        std::os::unix::fs::symlink(&exe, &link).unwrap();
        let (place, _) = unsafe_place(&link).unwrap();
        if unsafe_place(&target).is_none() {
            assert_eq!(place, open.path(), "the place at fault is named");
        }
        // So is one met on the way, through a directory link or a second link.
        let mine = tempfile::tempdir_in(&target).unwrap();
        std::fs::set_permissions(mine.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        let bin = mine.path().join("bin");
        std::os::unix::fs::symlink(open.path(), &bin).unwrap();
        assert!(unsafe_place(&bin.join("agnt")).is_some());
        let second = mine.path().join("agnt");
        std::os::unix::fs::symlink(&link, &second).unwrap();
        assert!(unsafe_place(&second).is_some());
    }

    #[cfg(unix)]
    #[test]
    fn root_does_not_take_over_another_users_file() {
        if crate::approval::uid() != 0 {
            return; // Only root can make the file another user's.
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        std::fs::write(&path, "{}").unwrap();
        assert!(!someone_elses(&path));
        std::os::unix::fs::chown(&path, Some(65534), Some(65534)).unwrap();
        assert!(someone_elses(&path));
        // A file not made yet goes by the directory it would be made in.
        std::os::unix::fs::chown(dir.path(), Some(65534), Some(65534)).unwrap();
        assert!(someone_elses(&dir.path().join("new/hooks.json")));
    }

    #[cfg(unix)]
    #[test]
    fn a_link_to_a_device_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("settings.json");
        std::os::unix::fs::symlink("/dev/null", &link).unwrap();
        assert!(SettingsFile::load(&link).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_read_only_file_is_left_alone() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        std::fs::write(&path, "{}").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o444)).unwrap();
        let mut file = SettingsFile::load(&path).unwrap();
        put(&mut file.value, Provider::Claude, CMD).unwrap();
        assert!(file.save().unwrap_err().contains("read-only"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{}");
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
