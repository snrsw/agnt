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
pub fn settings_file(provider: Provider) -> Option<PathBuf> {
    match provider {
        Provider::Claude => crate::transcript::default_claude_home().map(|h| h.join("settings.json")),
        Provider::Codex => codex::default_codex_home().map(|h| h.join("hooks.json")),
    }
}

/// The hook line as the tool will run it: plain `agnt` when the `agnt` on
/// `PATH` is this binary, so the line works for every agnt the user puts
/// there later and reads the same on every machine; otherwise this binary's
/// full path, so the hook runs the agnt that installed it. A full path is
/// refused where someone else could swap the binary, since the tool runs it
/// on every prompt.
pub fn hook_command(provider: Provider) -> Result<String, String> {
    let this = std::env::current_exe().ok().and_then(|p| p.canonicalize().ok());
    let on_path = find_in_absolute_path("agnt").and_then(|p| p.canonicalize().ok());
    let program = match this {
        Some(exe) if on_path.as_ref() != Some(&exe) => {
            // agnt knows its hook by the name `agnt`; under another name it
            // would add the hook again on every run and never take it out.
            if exe.file_name().and_then(|n| n.to_str()) != Some("agnt") {
                return Err(format!(
                    "this agnt is {}, not named `agnt`, so the hook could not be found again to update or take out. Put it on your PATH as `agnt`, or name the file `agnt`, and run this again",
                    exe.display()
                ));
            }
            if let Some(why) = unsafe_place(&exe) {
                return Err(format!(
                    "this agnt ({}) is in a place {why}, and the hook would run it on every permission prompt. Put agnt where only you can change it, such as a directory on your PATH, and run this again",
                    exe.display()
                ));
            }
            codex::shell_quote(&exe.to_string_lossy())
        }
        _ => "agnt".to_string(),
    };
    Ok(format!("{program} hook permission {}", provider.as_str()))
}

/// Why `exe` is no place to run a hook from: it, or a directory above it,
/// belongs to someone other than the user or root, or others may change it.
/// A shared sticky directory such as `/tmp` is fine: its sticky bit keeps
/// others from renaming or replacing what the user put there.
#[cfg(unix)]
fn unsafe_place(exe: &Path) -> Option<&'static str> {
    use std::os::unix::fs::MetadataExt;
    let me = crate::approval::uid();
    for path in exe.ancestors() {
        let Ok(meta) = std::fs::metadata(path) else {
            return Some("agnt cannot check");
        };
        if meta.uid() != me && meta.uid() != 0 {
            return Some("another user owns");
        }
        let sticky = meta.mode() & 0o1000 != 0;
        if meta.mode() & 0o022 != 0 && !(meta.is_dir() && sticky) {
            return Some("other users, or your group, can change");
        }
    }
    None
}

#[cfg(not(unix))]
fn unsafe_place(_exe: &Path) -> Option<&'static str> {
    None
}

/// A hook line split into words as a POSIX shell would: quotes and
/// backslashes are taken out. Enough to find agnt in a line agnt wrote or
/// one written by hand; nothing is expanded.
fn shell_words(line: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word: Option<String> = None;
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        match c {
            c if c.is_whitespace() => words.extend(word.take()),
            '\'' => {
                let w = word.get_or_insert_with(String::new);
                w.extend(chars.by_ref().take_while(|&c| c != '\''));
            }
            '"' => {
                let w = word.get_or_insert_with(String::new);
                while let Some(c) = chars.next() {
                    match c {
                        '"' => break,
                        '\\' => w.extend(chars.next()),
                        c => w.push(c),
                    }
                }
            }
            '\\' => word.get_or_insert_with(String::new).extend(chars.next()),
            c => word.get_or_insert_with(String::new).push(c),
        }
    }
    words.extend(word);
    words
}

/// How a hook line that runs agnt's hook names agnt.
#[derive(Debug, PartialEq, Eq)]
enum Program {
    /// A path to agnt, first on the line.
    Path(String),
    /// Plain `agnt`, first on the line, found on `PATH` when it runs.
    Bare,
    /// After something else, such as `env X=1`: not judged.
    Wrapped,
}

impl Program {
    /// Whether the agnt it names is gone: a path that is no longer an
    /// executable file (a build directory cleaned, a store path collected),
    /// or a bare `agnt` no longer on `PATH`.
    fn gone(&self) -> bool {
        match self {
            Program::Path(p) => !is_executable(Path::new(p)),
            Program::Bare => find_in_absolute_path("agnt").is_none(),
            Program::Wrapped => false,
        }
    }
}

/// How a hook line names agnt, or `None` when it runs something other than
/// agnt's permission hook for `provider`. The line may carry more around it,
/// such as `env X=1` before or a redirection after.
fn agnt_program(command: &str, provider: Provider) -> Option<Program> {
    let words = shell_words(command);
    let at = words
        .windows(3)
        .position(|w| w == ["hook", "permission", provider.as_str()])?;
    let program = words.get(at.checked_sub(1)?)?;
    if program.rsplit('/').next() != Some("agnt") {
        return None;
    }
    Some(match (at, program.as_str()) {
        (1, "agnt") => Program::Bare,
        (1, _) => Program::Path(program.clone()),
        _ => Program::Wrapped,
    })
}

/// Whether a hook line runs agnt's permission hook for `provider`, by
/// whatever path to agnt it names.
pub fn is_agnt_hook(command: &str, provider: Provider) -> bool {
    agnt_program(command, provider).is_some()
}

/// Whether a hook line runs agnt's hook for `provider` with an agnt that is
/// gone.
fn is_gone_hook(command: &str, provider: Provider) -> bool {
    agnt_program(command, provider).is_some_and(|p| p.gone())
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

/// `entries`, to change in place.
fn entries_mut(root: &mut Value) -> impl Iterator<Item = &mut Value> {
    root.get_mut("hooks")
        .and_then(|h| h.get_mut(EVENT))
        .and_then(Value::as_array_mut)
        .into_iter()
        .flatten()
        .filter_map(|g| g.get_mut("hooks").and_then(Value::as_array_mut))
        .flatten()
}

fn command_of(entry: &Value) -> Option<&str> {
    entry.get("command").and_then(Value::as_str)
}

/// The hook lines in `root` that run agnt's hook for `provider`.
fn agnt_hooks(root: &Value, provider: Provider) -> Vec<String> {
    entries(root)
        .filter_map(command_of)
        .filter(|c| is_agnt_hook(c, provider))
        .map(str::to_string)
        .collect()
}

/// The hook line in place, when `root` runs agnt's hook for `provider` and
/// none of its entries names an agnt that is gone: nothing to do.
fn in_order(root: &Value, provider: Provider) -> Option<String> {
    let found = agnt_hooks(root, provider);
    if found.iter().any(|c| is_gone_hook(c, provider)) {
        return None;
    }
    found.into_iter().next()
}

/// What `install_into` did.
#[derive(Debug, PartialEq, Eq)]
enum Change {
    Added(String),
    /// Entries named an agnt that is gone; each now runs `now`, where it
    /// stands, with its matcher and other settings. `was` is the first.
    Replaced {
        was: String,
        now: String,
    },
    /// The hook was there and working already.
    Present(String),
}

/// Make sure `root` runs agnt's hook for `provider`: leave working entries
/// as they are, point every entry whose agnt is gone at `command`, or add
/// one. Nothing else is taken out or moved. A file whose shape is not the
/// tool's is refused rather than reshaped.
fn install_into(root: &mut Value, provider: Provider, command: &str) -> Result<Change, String> {
    if let Some(found) = in_order(root, provider) {
        return Ok(Change::Present(found));
    }
    let mut was = None;
    for entry in entries_mut(root) {
        if let Some(c) = command_of(entry).filter(|c| is_gone_hook(c, provider)) {
            was.get_or_insert_with(|| c.to_string());
            entry["command"] = json!(command);
        }
    }
    if let Some(was) = was {
        return Ok(Change::Replaced {
            was,
            now: command.to_string(),
        });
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
    Ok(Change::Added(command.to_string()))
}

/// Whether a hook line is agnt's hook and nothing else, so taking it out
/// takes out nothing of the user's. A line that runs agnt among other
/// commands is the user's own and is left for them.
fn is_only_agnt_hook(command: &str, provider: Provider) -> bool {
    is_agnt_hook(command, provider) && shell_words(command).len() == 4
}

/// Take out every entry that is agnt's hook alone, then whatever that left
/// empty. Returns how many it took out.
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
        list.retain(|h| !command_of(h).is_some_and(|c| is_only_agnt_hook(c, provider)));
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
        if someone_elses(&self.path) {
            return Err(format!(
                "{} belongs to another user; run this as that user, not with sudo, so the file stays theirs",
                self.path.display()
            ));
        }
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
        if permissions.as_ref().is_some_and(|p| p.readonly()) {
            return Err(format!("{} is read-only; left as it is", real.display()));
        }
        crate::storage::atomic::write_atomic_with(&real, &bytes, permissions).map_err(|e| {
            // The reason alone: the path in the error may be a temporary
            // file that was never made.
            let e = match e {
                crate::storage::StorageError::Io { source, .. } => {
                    std::io::Error::from(source.kind()).to_string()
                }
                e => e.to_string(),
            };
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
        return format!("in {} ({CODEX_TRUST})", config.display());
    }
    let file = match SettingsFile::load(&path) {
        Ok(f) => f.value,
        Err(e) => return format!("✗ {e}"),
    };
    let trust = match provider {
        Provider::Codex => format!("; {CODEX_TRUST}"),
        Provider::Claude => String::new(),
    };
    if let Some(cmd) = in_order(&file, provider) {
        return format!("installed in {} (`{cmd}`{trust})", path.display());
    }
    match agnt_hooks(&file, provider)
        .into_iter()
        .find(|c| is_gone_hook(c, provider))
    {
        Some(cmd) => format!(
            "✗ `{cmd}` in {} runs an agnt that is gone; `agnt hook install` points it at this one",
            path.display()
        ),
        None => "not installed (`agnt hook install` adds it)".to_string(),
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

/// Finds a hook written in the form Codex documents, a `command = "..."`
/// line of its own. A hook written as an inline table on one line is not
/// seen, so `install` would add a second one to `hooks.json`; reading TOML
/// properly would take a parser for this one check.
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

/// Make sure the settings file at `path` runs agnt's hook for `provider`,
/// and write it if that changed it.
fn install_one(provider: Provider, path: &Path) -> Result<(Change, SettingsFile), String> {
    let mut file = SettingsFile::load(path)?;
    if let Some(found) = in_order(&file.value, provider) {
        return Ok((Change::Present(found), file));
    }
    // Worked out only when there is something to write, so a working hook
    // is reported as such wherever this agnt runs from.
    let command = hook_command(provider)?;
    let change = install_into(&mut file.value, provider, &command)
        .map_err(|why| format!("{} was left as it is: {why}", path.display()))?;
    file.save()?;
    Ok((change, file))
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
        let (change, file) = match install_one(provider, &path) {
            Ok(done) => done,
            Err(e) => {
                failed = true;
                eprintln!("{name}: {e}");
                // No lines to copy where the hook line itself was refused.
                if let Ok(command) = hook_command(provider) {
                    eprintln!(
                        "  Add this to {} yourself, or to the file it is made from if a tool manages it:",
                        path.display()
                    );
                    for line in snippet(&command).lines() {
                        eprintln!("  {line}");
                    }
                }
                continue;
            }
        };
        let command = match change {
            Change::Present(found) => {
                println!("{name}: already in {} (`{found}`)", path.display());
                if provider == Provider::Codex {
                    println!("  {CODEX_TRUST}; if you have not yet, open /hooks in Codex and trust it.");
                }
                None
            }
            Change::Replaced { was, now } => {
                println!(
                    "{name}: `{was}` ran an agnt that is gone; replaced it with `{now}` in {}",
                    path.display()
                );
                Some(now)
            }
            Change::Added(command) => {
                println!("{name}: added `{command}` to {}", path.display());
                Some(command)
            }
        };
        if let Some(command) = command {
            changed = true;
            if !command.starts_with("agnt ") {
                println!(
                    "  It names this agnt by its path, since `agnt` on PATH is another one or none. If that path goes away, run `agnt hook install` again."
                );
            }
            if provider == Provider::Codex {
                println!("  {CODEX_TRUST}: open /hooks in Codex and trust this hook.");
            }
        }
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
        chosen(named).0
    };
    let mut failed = false;
    for provider in providers {
        let name = tool_name(provider);
        let Some(path) = settings_file(provider) else {
            continue;
        };
        if let Some(config) = inline_in_codex_config(provider) {
            println!(
                "{name}: {} runs the hook too; agnt does not edit that file, so take it out there",
                config.display()
            );
        }
        let result = SettingsFile::load(&path).and_then(|mut file| {
            let removed = remove(&mut file.value, provider);
            if removed > 0 {
                file.save()?;
            }
            Ok((removed, agnt_hooks(&file.value, provider)))
        });
        match result {
            Ok((removed, left)) => {
                if removed == 0 {
                    println!("{name}: no agnt hook of its own in {}", path.display());
                } else {
                    println!("{name}: took the agnt hook out of {}", path.display());
                }
                // Lines that run agnt among other commands are the user's.
                for line in left {
                    println!("  Left `{line}` as it is, since it runs more than agnt; edit it yourself.");
                }
            }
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
        let gone = |line: &str| is_gone_hook(line, Provider::Claude);
        assert!(gone("/nonexistent/bin/agnt hook permission claude"));
        assert!(gone("'/nonexistent/a b/agnt' hook permission claude"));
        // Not judged: the line starts with another program.
        assert!(!gone("env X=1 /nonexistent/agnt hook permission claude"));
        let (_dir, mine) = fake_agnt();
        assert!(!gone(&mine));
    }

    #[test]
    fn a_path_agnt_quoted_reads_back_as_itself() {
        for path in ["/tmp/o'b/agnt", "/tmp/a  b/agnt", "/tmp/a\\b/agnt", "/x/agnt"] {
            let line = format!("{} hook permission claude", codex::shell_quote(path));
            assert_eq!(
                agnt_program(&line, Provider::Claude),
                Some(Program::Path(path.to_string())),
                "{line}"
            );
        }
        assert_eq!(
            shell_words(r#"a "b \" c" d\ e 'f'g"#),
            ["a", "b \" c", "d e", "fg"]
        );
    }

    #[test]
    fn a_gone_agnt_is_replaced_where_it_stood() {
        let gone = |dir: &str| format!("/gone/{dir}/agnt hook permission claude");
        let (_dir, mine) = fake_agnt();
        let mut root = json!({"hooks": {EVENT: [
            {"matcher": "Bash", "hooks": [
                {"type": "command", "command": gone("a"), "timeout": 120},
                {"type": "command", "command": "logger"}
            ]},
            {"matcher": "Edit|Write", "hooks": [{"type": "command", "command": gone("b")}]},
            {"matcher": "Read", "hooks": [{"type": "command", "command": mine.clone()}]}
        ]}});
        assert_eq!(
            install_into(&mut root, Provider::Claude, &mine),
            Ok(Change::Replaced {
                was: gone("a"),
                now: mine.clone()
            })
        );
        assert_eq!(
            root,
            json!({"hooks": {EVENT: [
                {"matcher": "Bash", "hooks": [
                    {"type": "command", "command": mine.clone(), "timeout": 120},
                    {"type": "command", "command": "logger"}
                ]},
                {"matcher": "Edit|Write", "hooks": [{"type": "command", "command": mine.clone()}]},
                {"matcher": "Read", "hooks": [{"type": "command", "command": mine.clone()}]}
            ]}})
        );
        assert_eq!(in_order(&root, Provider::Claude), Some(mine));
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
            Ok(Change::Added(mine.clone()))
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
    fn remove_takes_out_only_what_it_emptied() {
        let mut root = json!({});
        install_into(&mut root, Provider::Codex, "agnt hook permission codex").unwrap();
        assert_eq!(remove(&mut root, Provider::Codex), 1);
        assert_eq!(root, json!({}));
        // A group the user left empty stays; nothing of theirs goes.
        let mut theirs = json!({"hooks": {EVENT: [{"hooks": []}]}});
        assert_eq!(remove(&mut theirs, Provider::Codex), 0);
        assert_eq!(theirs, json!({"hooks": {EVENT: [{"hooks": []}]}}));
        // A line that runs more than agnt is the user's own.
        let line = "my-logger --tag x && agnt hook permission codex";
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
        // Not seen: the inline-table form (see `has_inline_hook`).
        assert!(!has_inline_hook(
            "hooks = [{ type = \"command\", command = \"agnt hook permission codex\" }]\n"
        ));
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

    #[cfg(unix)]
    #[test]
    fn root_does_not_take_over_another_users_file() {
        if crate::approval::uid() != 0 {
            return; // Only root can make the file another user's.
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        std::fs::write(&path, "{}").unwrap();
        std::os::unix::fs::chown(&path, Some(65534), Some(65534)).unwrap();
        let mut file = SettingsFile::load(&path).unwrap();
        install_into(&mut file.value, Provider::Claude, CMD).unwrap();
        assert!(file.save().is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{}");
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
        install_into(&mut file.value, Provider::Claude, CMD).unwrap();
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
