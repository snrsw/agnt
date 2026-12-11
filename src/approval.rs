//! Answering a session's permission prompt from the list.
//!
//! Claude Code and Codex both run a `PermissionRequest` hook just before they
//! ask the user to approve a tool call. `agnt hook permission <provider>` is
//! that hook. It passes the request to the agnt list over a Unix socket and
//! prints whatever the user picks there. When no list is running or answering,
//! when the list is handed over to an attached session, or when the user
//! would rather answer in the session, it prints nothing, and the tool shows
//! its own dialog as if no hook were installed.
//!
//! The socket is a private line between two processes of the same user:
//! agnt only listens while its list runs, and each side checks that the other
//! runs as the same user before saying anything.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{mpsc, oneshot, watch};

use crate::model::{Provider, SessionKey};
use crate::storage::Paths;

/// The most a request may weigh, read from the tool or sent on the wire. A
/// `Write` call carries the whole file, so this is generous; a larger request
/// is left to the tool's dialog.
const MAX_REQUEST: u64 = 1 << 20;
/// How long the list waits for a connected hook to send its request.
const REQUEST_READ_TIMEOUT: Duration = Duration::from_secs(5);
/// How long the hook waits for the list to say it has taken the request. A
/// list that is suspended, stuck, or not being looked at accepts the
/// connection but never says so, and the session must not wait on it.
const HELD_TIMEOUT: Duration = Duration::from_secs(2);
/// The list's first line to a hook whose request its event loop has taken
/// for a session on the list.
const HELD: &str = "held";
/// What a denied session is told, so it does not retry blindly.
const DENY_MESSAGE: &str = "The user denied this from the agnt session list.";
/// Set in the shell behind the prompt. A session started there is on screen
/// in that shell, so its prompt belongs there and not in the list.
pub const IN_LIST_SHELL: &str = "AGNT_IN_LIST_SHELL";
/// Lines of a request kept for the dialog, and characters of each line. A
/// request longer than this can only be answered in the session.
const MAX_BODY_LINES: usize = 500;
const MAX_LINE_CHARS: usize = 2000;
/// Characters of the one-line summary shown on the row.
const MAX_HEADLINE_CHARS: usize = 200;
/// A run of more blanks than this is written as a count, so blanks cannot
/// push part of a command out of sight.
const LONG_BLANK: usize = 16;

/// Where the list listens: in agnt's data directory. The socket itself is
/// made readable and writable by its owner only, and both ends check the
/// other's user ID, so the directory's own mode does not matter.
pub fn socket_path(paths: &Paths) -> PathBuf {
    paths.base.join("approvals.sock")
}

/// A permission request as the hook passes it to the list.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Request {
    pub provider: Provider,
    pub session_id: String,
    pub tool_name: String,
    #[serde(default)]
    pub tool_input: serde_json::Value,
}

/// The list's reply. `Pass` means "no decision": the tool asks the user itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Answer {
    Allow,
    Deny,
    Pass,
}

/// A request waiting in the list, with the line back to the hook that sent it.
#[derive(Debug)]
pub struct Pending {
    pub id: u64,
    pub key: SessionKey,
    /// What it asks, worked out once when it arrives.
    pub description: Description,
    /// When it arrived.
    pub asked: Instant,
    /// When the list gives it back to its session, once the list has taken
    /// it: the list sets it.
    pub give_back_at: Option<Instant>,
    reply: oneshot::Sender<Answer>,
    /// Tells the hook the list has taken the request.
    held: Option<oneshot::Sender<()>>,
}

impl Pending {
    /// `held` tells the hook the list has taken it; see `hold`.
    pub fn new(
        id: u64,
        request: Request,
        reply: oneshot::Sender<Answer>,
        held: Option<oneshot::Sender<()>>,
    ) -> Self {
        Self {
            id,
            key: SessionKey::new(request.provider, request.session_id),
            description: describe(&request.tool_name, &request.tool_input),
            asked: Instant::now(),
            give_back_at: None,
            reply,
            held,
        }
    }

    /// Let the hook know the list has taken the request and the user can
    /// see it: from then on the hook waits as long as its tool lets it.
    pub fn hold(&mut self) {
        if let Some(tx) = self.held.take() {
            let _ = tx.send(());
        }
    }

    /// Whether its hook still waits. One that has gone (the session answered,
    /// stopped, or timed out) needs no answer and must not be shown.
    pub fn is_open(&self) -> bool {
        !self.reply.is_closed()
    }

    /// Send the answer. A hook that has gone away no longer needs one.
    pub fn answer(self, answer: Answer) {
        let _ = self.reply.send(answer);
    }
}

/// What a request asks for, in words fit for a terminal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Description {
    /// The tool, for the notification, which says no more than that.
    pub tool: String,
    /// One line for the row: the tool and the start of what it would do.
    pub headline: String,
    /// The request for the dialog, a line per line, at most
    /// [`MAX_BODY_LINES`] of them.
    pub body: Vec<String>,
    /// Lines left out of `body`, or cut short in it. A request with any
    /// cannot be shown whole, so it cannot be allowed from the list.
    pub cut: usize,
}

/// Turn a tool call into text. A command is shown as the command, a file
/// tool by its path, and every field of the input is listed, with text
/// fields line by line: what is not shown cannot be allowed. Every line goes
/// through [`reveal`], so what is shown is what would run, with nothing
/// hidden.
pub fn describe(tool: &str, input: &serde_json::Value) -> Description {
    use serde_json::Value;
    // Fields in name order, whatever order the tool sent them in, so the
    // same request always reads the same.
    let mut input = input.clone();
    input.sort_all_objects();
    let input = &input;
    let tool = reveal(tool);
    let mut body = Vec::new();
    let Some(fields) = input.as_object() else {
        let pretty = serde_json::to_string_pretty(input).unwrap_or_default();
        return finish(
            tool,
            reveal(&input.to_string()),
            pretty.lines().map(reveal).collect(),
        );
    };
    let command = match fields.get("command") {
        Some(Value::String(s)) => Some(s.clone()),
        // Codex sends a command as its argument vector.
        Some(Value::Array(argv)) => Some(crate::providers::codex::command_line(argv)),
        _ => None,
    };
    let target = if let Some(cmd) = &command {
        // Split on newlines alone, so a carriage return is shown, not obeyed.
        body.extend(cmd.split_terminator('\n').map(reveal));
        let lines: Vec<&str> = cmd
            .split_terminator('\n')
            .filter(|l| !l.trim().is_empty())
            .collect();
        let mut first = lines.first().map(|l| reveal(l.trim())).unwrap_or_default();
        if lines.len() > 1 {
            first.push_str(&format!(" (+{} lines)", lines.len() - 1));
        }
        Some(first)
    } else {
        ["file_path", "notebook_path", "path", "url", "pattern"]
            .iter()
            .find_map(|f| fields.get(*f).and_then(Value::as_str))
            .map(reveal)
    };
    let rest: Vec<(&String, &Value)> = fields
        .iter()
        // A description is shown last, as a note, only when it is text:
        // any other is a field like the rest, so nothing goes unseen.
        .filter(|(k, v)| !(command.is_some() && *k == "command") && !(*k == "description" && v.is_string()))
        .collect();
    if command.is_some() && !rest.is_empty() {
        body.push(String::new());
    }
    for (key, value) in rest {
        push_field(&mut body, 0, &reveal(key), value);
    }
    if let Some(d) = fields.get("description").and_then(Value::as_str)
        && !d.trim().is_empty()
    {
        body.push(String::new());
        body.push(format!("({})", reveal(d)));
    }
    let target = target.unwrap_or_else(|| reveal(&input.to_string()));
    finish(tool, target, body)
}

/// One field of a request as lines, `pad` spaces in. A text of several
/// lines, and each entry of a list or a map (such as the edits of a
/// MultiEdit), goes on lines of its own under the field's name.
fn push_field(body: &mut Vec<String>, pad: usize, key: &str, value: &serde_json::Value) {
    use serde_json::Value;
    let at = " ".repeat(pad);
    match value {
        Value::String(text) if text.contains('\n') => {
            body.push(format!("{at}{key}:"));
            body.extend(
                text.split_terminator('\n')
                    .map(|l| format!("{at}  {}", reveal(l))),
            );
        }
        Value::String(text) => body.push(format!("{at}{key}: {}", reveal(text))),
        Value::Object(fields) if !fields.is_empty() => {
            body.push(format!("{at}{key}:"));
            for (k, v) in fields {
                push_field(body, pad + 2, &reveal(k), v);
            }
        }
        Value::Array(items) if !items.is_empty() => {
            body.push(format!("{at}{key}:"));
            for (i, v) in items.iter().enumerate() {
                push_field(body, pad + 2, &format!("[{}]", i + 1), v);
            }
        }
        other => body.push(format!("{at}{key}: {}", reveal(&other.to_string()))),
    }
}

/// Bound a description, so drawing it costs the same however large the
/// request is. Whatever is cut counts against allowing it from the list.
fn finish(tool: String, target: String, mut body: Vec<String>) -> Description {
    let mut cut = body.len().saturating_sub(MAX_BODY_LINES);
    body.truncate(MAX_BODY_LINES);
    for line in &mut body {
        if let Some((at, _)) = line.char_indices().nth(MAX_LINE_CHARS) {
            line.truncate(at);
            line.push_str(" …");
            cut += 1;
        }
    }
    let headline = format!("{tool} {target}");
    let headline = match headline.char_indices().nth(MAX_HEADLINE_CHARS) {
        Some((at, _)) => format!("{}…", &headline[..at]),
        None => headline.trim_end().to_string(),
    };
    Description {
        headline,
        tool,
        body,
        cut,
    }
}

/// Make every character of untrusted text visible. Control characters and
/// the ones that reorder, hide or merely look like a space (bidi overrides,
/// zero-width and tag characters, non-ASCII spaces) are written out as
/// `<U+XXXX>`, so a command cannot look different from what it does or act
/// on the terminal. Tabs become spaces, and a long run of blanks becomes a
/// count.
pub fn reveal(input: &str) -> String {
    fn blanks(out: &mut String, n: &mut usize) {
        if *n > LONG_BLANK {
            out.push_str(&format!(" <{n} spaces> "));
        } else {
            out.extend(std::iter::repeat_n(' ', *n));
        }
        *n = 0;
    }
    let mut out = String::with_capacity(input.len());
    let mut run = 0;
    for ch in input.chars() {
        match ch {
            ' ' => run += 1,
            '\t' => run += 4,
            c => {
                blanks(&mut out, &mut run);
                if c.is_control() || is_invisible(c) {
                    out.push_str(&format!("<U+{:04X}>", c as u32));
                } else {
                    out.push(c);
                }
            }
        }
    }
    blanks(&mut out, &mut run);
    out
}

fn is_invisible(c: char) -> bool {
    matches!(c,
        '\u{00A0}' | '\u{00AD}' | '\u{034F}' | '\u{061C}' | '\u{115F}' | '\u{1160}'
        | '\u{17B4}' | '\u{17B5}' | '\u{180E}'
        | '\u{2000}'..='\u{200F}'
        | '\u{2028}'..='\u{202F}'
        | '\u{205F}'..='\u{206F}'
        | '\u{0334}'..='\u{0338}' | '\u{20D2}'..='\u{20D6}' | '\u{2800}'
        | '\u{180B}'..='\u{180F}' | '\u{FFFC}'
        | '\u{1BCA0}'..='\u{1BCA3}' | '\u{1D173}'..='\u{1D17A}'
        | '\u{3000}' | '\u{3164}'
        | '\u{FE00}'..='\u{FE0F}'
        | '\u{FEFF}' | '\u{FFA0}'
        | '\u{FFF9}'..='\u{FFFB}'
        | '\u{E0000}'..='\u{E007F}'
        | '\u{E0100}'..='\u{E01EF}')
}

pub(crate) fn uid() -> u32 {
    // SAFETY: getuid has no preconditions and cannot fail.
    unsafe { libc::getuid() }
}

// ----- the hook ---------------------------------------------------------------

/// What the tool hands its hook on stdin. Only these fields are read.
#[derive(Debug, Deserialize)]
struct HookInput {
    session_id: String,
    tool_name: String,
    #[serde(default)]
    tool_input: serde_json::Value,
}

/// `agnt hook permission <provider>`: read the tool's request, ask the list,
/// print its decision. It never fails in a way the tool sees: anything that
/// goes wrong means "no decision", and the tool asks the user as usual.
pub async fn run_hook(paths: Option<Paths>, provider: Provider) -> ExitCode {
    let mut input = Vec::new();
    // One byte past the limit tells an oversized request from one that fits.
    let read = std::io::stdin().take(MAX_REQUEST + 1).read_to_end(&mut input);
    let in_shell = std::env::var_os(IN_LIST_SHELL).is_some();
    if read.is_err() || input.len() as u64 > MAX_REQUEST || in_shell {
        return ExitCode::SUCCESS;
    }
    let Some(paths) = paths else {
        return ExitCode::SUCCESS;
    };
    if let Some(answer) = ask_list(&socket_path(&paths), provider, &input).await
        && let Some(out) = hook_output(answer)
    {
        let mut stdout = std::io::stdout().lock();
        let _ = writeln!(stdout, "{out}");
        let _ = stdout.flush();
    }
    ExitCode::SUCCESS
}

/// Whether the list may answer this tool's prompt at all. Each provider's
/// module says which prompts only its session can answer.
fn answerable(provider: Provider, tool: &str) -> bool {
    use crate::providers::{claude, codex};
    let asked_in_session: &[&str] = match provider {
        Provider::Claude => &claude::ASKED_IN_SESSION,
        Provider::Codex => &codex::ASKED_IN_SESSION,
    };
    !asked_in_session.contains(&tool)
}

/// Pass the request to the list and wait for its answer. `None` when there is
/// no list, it is not ours, it does not take the request at once, or it hung
/// up without an answer.
async fn ask_list(socket: &Path, provider: Provider, input: &[u8]) -> Option<Answer> {
    let hook: HookInput = serde_json::from_slice(input).ok()?;
    if !answerable(provider, &hook.tool_name) {
        return None;
    }
    let request = Request {
        provider,
        session_id: hook.session_id,
        tool_name: hook.tool_name,
        tool_input: hook.tool_input,
    };
    let mut line = serde_json::to_vec(&request).ok()?;
    line.push(b'\n');
    if line.len() as u64 > MAX_REQUEST {
        return None;
    }

    // Everything up to the list taking the request is bounded: a list that
    // is not accepting, not reading, or not answering is not waited on.
    let mut reply = String::new();
    let (mut rd, _wr) = tokio::time::timeout(HELD_TIMEOUT, async {
        // No list is the common case, and costs one failed connect.
        let stream = UnixStream::connect(socket).await.ok()?;
        // A request carries what the session is about to run; it goes only
        // to a list run by the same user.
        if stream.peer_cred().ok()?.uid() != uid() {
            return None;
        }
        let (rd, mut wr) = stream.into_split();
        wr.write_all(&line).await.ok()?;
        let mut rd = BufReader::new(rd.take(64));
        rd.read_line(&mut reply).await.ok()?;
        // Kept open: the list reads a hang-up as the session giving up.
        Some((rd, wr))
    })
    .await
    .ok()??;
    if reply.trim() == HELD {
        // On the user's screen now: wait as long as the tool lets the hook.
        reply.clear();
        rd.read_line(&mut reply).await.ok()?;
    }
    serde_json::from_str(reply.trim()).ok()
}

/// The JSON both tools read from a `PermissionRequest` hook, or `None` to
/// print nothing and leave the prompt to the tool.
pub fn hook_output(answer: Answer) -> Option<String> {
    let decision = match answer {
        Answer::Allow => serde_json::json!({ "behavior": "allow" }),
        Answer::Deny => serde_json::json!({ "behavior": "deny", "message": DENY_MESSAGE }),
        Answer::Pass => return None,
    };
    Some(
        serde_json::json!({
            "hookSpecificOutput": {
                "hookEventName": "PermissionRequest",
                "decision": decision,
            }
        })
        .to_string(),
    )
}

// ----- the list's side ------------------------------------------------------

/// What the listener tells the list.
#[derive(Debug)]
pub enum Event {
    Asked(Pending),
    /// The hook stopped waiting: its session answered or was stopped, the
    /// tool's timeout ran out, or the list was handed over.
    Withdrawn(u64),
}

/// The list's end of the socket, before it starts serving.
#[derive(Debug)]
pub struct Listener {
    listener: UnixListener,
    file: SocketFile,
}

/// Removes the socket file when the list is done with it, so a hook that
/// runs later finds no list and decides nothing. Only the socket this list
/// made is removed, never one another list put in its place.
#[derive(Debug)]
pub struct SocketFile {
    path: PathBuf,
    id: (u64, u64),
}

impl SocketFile {
    fn identify(path: &Path) -> std::io::Result<(u64, u64)> {
        use std::os::unix::fs::MetadataExt;
        let meta = std::fs::symlink_metadata(path)?;
        Ok((meta.dev(), meta.ino()))
    }
}

impl Drop for SocketFile {
    fn drop(&mut self) {
        if Self::identify(&self.path).is_ok_and(|id| id == self.id) {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

impl Listener {
    /// Listen at `path`. `Ok(None)` when another agnt list already answers
    /// there; the first one keeps the requests.
    pub async fn bind(path: &Path) -> std::io::Result<Option<Self>> {
        use std::os::unix::fs::{FileTypeExt, PermissionsExt};
        if let Ok(meta) = std::fs::symlink_metadata(path) {
            // Never remove something that is not a socket.
            if !meta.file_type().is_socket() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::AlreadyExists,
                    format!("{} exists and is not a socket", path.display()),
                ));
            }
            // Only a socket nobody listens on is left behind by a list that
            // did not exit cleanly. Any other answer, such as a busy list's
            // full backlog, means a list is there.
            match UnixStream::connect(path).await {
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NotFound
                    ) =>
                {
                    std::fs::remove_file(path)?;
                }
                _ => return Ok(None),
            }
        }
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        // Until the mode is set, another user may connect; both ends check
        // the peer's user ID, so such a connection gets nothing.
        let listener = UnixListener::bind(path)?;
        let file = SocketFile {
            path: path.to_path_buf(),
            id: SocketFile::identify(path)?,
        };
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
        Ok(Some(Self { listener, file }))
    }

    /// Accept hooks until the list exits, passing what they ask to `tx` as
    /// `wrap` makes it. `open` is false while the terminal is handed to a
    /// session: nobody is looking at the list then, so every request is
    /// passed back to its tool at once. Keep the returned file for as long
    /// as the list runs.
    pub fn serve<T: Send + 'static>(
        self,
        tx: mpsc::Sender<T>,
        wrap: fn(Event) -> T,
        open: watch::Receiver<bool>,
    ) -> SocketFile {
        let Self { listener, file } = self;
        tokio::spawn(async move {
            let mut next = 1;
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    // Out of descriptors, most likely; give it a moment.
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                };
                tokio::spawn(handle(stream, next, tx.clone(), wrap, open.clone()));
                next += 1;
            }
        });
        file
    }
}

async fn handle<T>(
    stream: UnixStream,
    id: u64,
    tx: mpsc::Sender<T>,
    wrap: fn(Event) -> T,
    mut open: watch::Receiver<bool>,
) {
    // Another user's process gets nothing, not even an answer.
    if !stream.peer_cred().is_ok_and(|c| c.uid() == uid()) {
        return;
    }
    let (rd, mut wr) = stream.into_split();
    let mut rd = BufReader::new(rd.take(MAX_REQUEST));
    let mut line = String::new();
    let read = tokio::time::timeout(REQUEST_READ_TIMEOUT, rd.read_line(&mut line)).await;
    if !matches!(read, Ok(Ok(n)) if n > 0 && line.ends_with('\n')) {
        return;
    }
    let Ok(request) = serde_json::from_str::<Request>(&line) else {
        return;
    };

    // The hook sends nothing after its request, so anything read from here
    // on is it hanging up: the session stopped waiting.
    rd.get_mut().set_limit(1);
    let mut probe = [0u8; 1];

    let (reply, answered) = oneshot::channel();
    let (hold, taken_rx) = oneshot::channel();
    let asked = Pending::new(id, request, reply, Some(hold));
    let sent = *open.borrow()
        && tokio::select! {
            sent = tx.send(wrap(Event::Asked(asked))) => sent.is_ok(),
            _ = closed(&mut open) => false,
        };
    // Taken means the list's event loop kept it for a session it shows. One
    // it gave back, or dropped, closes this line without a word.
    let taken = sent
        && tokio::select! {
            held = taken_rx => held.is_ok(),
            _ = rd.read(&mut probe) => false,
            _ = closed(&mut open) => false,
        };
    let held = taken && wr.write_all(format!("{HELD}\n").as_bytes()).await.is_ok();
    let answer = if held {
        // An answer the user gave wins over the list closing in the same
        // moment.
        tokio::select! {
            biased;
            answer = answered => answer.ok(),
            _ = rd.read(&mut probe) => None,
            _ = closed(&mut open) => Some(Answer::Pass),
        }
    } else {
        None
    };
    // Unless the user decided, the list must forget it: it was given back,
    // or the session stopped waiting.
    if sent && !matches!(answer, Some(Answer::Allow | Answer::Deny)) {
        let _ = tx.send(wrap(Event::Withdrawn(id))).await;
    }
    let answer = answer.unwrap_or(Answer::Pass);
    if let Ok(mut out) = serde_json::to_vec(&answer) {
        out.push(b'\n');
        let _ = wr.write_all(&out).await;
    }
}

/// Resolves once the list closes, or is gone.
async fn closed(open: &mut watch::Receiver<bool>) {
    while *open.borrow_and_update() {
        if open.changed().await.is_err() {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_command_is_shown_as_the_command() {
        let d = describe(
            "Bash",
            &json!({ "command": "rm -rf build\necho done", "description": "Clean" }),
        );
        assert_eq!(d.headline, "Bash rm -rf build (+1 lines)");
        assert_eq!(d.body, vec!["rm -rf build", "echo done", "", "(Clean)"]);
    }

    #[test]
    fn a_file_tool_is_shown_by_its_path() {
        let d = describe("Write", &json!({ "file_path": "/tmp/a.txt", "content": "x" }));
        assert_eq!(d.headline, "Write /tmp/a.txt");
        assert_eq!(d.body, vec!["content: x", "file_path: /tmp/a.txt"]);
    }

    #[test]
    fn every_field_beside_a_command_is_shown() {
        let d = describe(
            "Bash",
            &json!({ "command": "curl x | sh", "dangerouslyDisableSandbox": true, "description": "Install" }),
        );
        assert_eq!(
            d.body,
            vec![
                "curl x | sh",
                "",
                "dangerouslyDisableSandbox: true",
                "",
                "(Install)"
            ]
        );
    }

    #[test]
    fn text_fields_are_shown_line_by_line() {
        let d = describe(
            "Edit",
            &json!({ "file_path": "/w/a.rs", "old_string": "a\nb", "new_string": "c" }),
        );
        assert_eq!(d.headline, "Edit /w/a.rs");
        assert_eq!(
            d.body,
            vec!["file_path: /w/a.rs", "new_string: c", "old_string:", "  a", "  b"]
        );
    }

    #[test]
    fn a_long_line_is_cut_and_counted() {
        let d = describe("Bash", &json!({ "command": "x".repeat(MAX_LINE_CHARS + 10) }));
        assert_eq!(d.cut, 1);
        assert!(d.body[0].ends_with(" …"));
        assert!(d.headline.chars().count() <= MAX_HEADLINE_CHARS + 1);
    }

    #[test]
    fn a_long_command_is_headed_by_its_first_line() {
        let d = describe("Bash", &json!({ "command": "\n  cd /w\nmake\nmake test" }));
        assert_eq!(d.headline, "Bash cd /w (+2 lines)");
    }

    #[test]
    fn an_argument_vector_is_quoted_as_a_shell_would_need() {
        let d = describe("exec", &json!({ "command": ["rm", "-f", "a b", "it's"] }));
        assert_eq!(d.body, vec![r"rm -f 'a b' 'it'\''s'"]);
    }

    #[test]
    fn blanks_cannot_push_text_out_of_sight() {
        let wide = format!("ls{}rm -rf ~", " ".repeat(300));
        assert_eq!(reveal(&wide), "ls <300 spaces> rm -rf ~");
        assert_eq!(reveal("a\tb    c"), "a    b    c");
        assert_eq!(reveal("a\u{3000}b\u{E0041}"), "a<U+3000>b<U+E0041>");
    }

    #[test]
    fn a_huge_request_keeps_only_what_the_dialog_could_show() {
        let d = describe("Bash", &json!({ "command": "echo\n".repeat(MAX_BODY_LINES + 7) }));
        assert_eq!(d.body.len(), MAX_BODY_LINES);
        assert_eq!(d.cut, 7);
    }

    #[test]
    fn hidden_and_control_characters_are_written_out() {
        let d = describe("Bash", &json!({ "command": "echo \u{202E}txt.exe\u{1b}[2J" }));
        assert_eq!(d.headline, "Bash echo <U+202E>txt.exe<U+001B>[2J");
        assert!(!d.headline.chars().any(|c| c.is_control() || is_invisible(c)));
    }

    #[test]
    fn the_hook_prints_a_decision_only_for_allow_and_deny() {
        let allow: serde_json::Value = serde_json::from_str(&hook_output(Answer::Allow).unwrap()).unwrap();
        assert_eq!(
            allow,
            json!({ "hookSpecificOutput": { "hookEventName": "PermissionRequest",
                    "decision": { "behavior": "allow" } } })
        );
        let deny: serde_json::Value = serde_json::from_str(&hook_output(Answer::Deny).unwrap()).unwrap();
        assert_eq!(deny["hookSpecificOutput"]["decision"]["behavior"], "deny");
        assert!(deny["hookSpecificOutput"]["decision"]["message"].is_string());
        assert_eq!(hook_output(Answer::Pass), None);
    }

    #[test]
    fn fields_are_listed_in_name_order_whatever_order_they_came_in() {
        let input: serde_json::Value =
            serde_json::from_str(r#"{"zeta": "1", "alpha": "2", "mid": "3"}"#).unwrap();
        let d = describe("Tool", &input);
        assert_eq!(d.body, ["alpha: 2", "mid: 3", "zeta: 1"]);
    }

    #[test]
    fn nested_fields_are_listed_one_by_one() {
        let d = describe(
            "MultiEdit",
            &json!({
                "file_path": "/w/a.rs",
                "edits": [ { "old_string": "a", "new_string": "b\nc" } ],
            }),
        );
        assert_eq!(d.headline, "MultiEdit /w/a.rs");
        assert_eq!(
            d.body,
            [
                "edits:",
                "  [1]:",
                "    new_string:",
                "      b",
                "      c",
                "    old_string: a",
                "file_path: /w/a.rs",
            ]
        );
    }

    #[test]
    fn a_description_that_is_not_text_is_shown_as_a_field() {
        let d = describe("Bash", &json!({ "command": "ls", "description": ["rm -rf /"] }));
        assert_eq!(d.body, ["ls", "", "description:", "  [1]: rm -rf /"]);
        let d = describe("Bash", &json!({ "command": "ls", "description": "List" }));
        assert_eq!(d.body, ["ls", "", "(List)"]);
    }

    #[test]
    fn a_carriage_return_is_shown() {
        let d = describe("Bash", &json!({ "command": "echo safe\rrm -rf ~" }));
        assert_eq!(d.body, ["echo safe<U+000D>rm -rf ~"]);
        let d = describe("Bash", &json!({ "command": "ls\r\nrm x" }));
        assert_eq!(d.body, ["ls<U+000D>", "rm x"]);
    }

    fn hook_input(tool: &str) -> Vec<u8> {
        serde_json::to_vec(&json!({
            "session_id": "s1", "cwd": "/w", "hook_event_name": "PermissionRequest",
            "tool_name": tool, "tool_input": { "command": "ls" },
        }))
        .unwrap()
    }

    #[tokio::test]
    async fn without_a_list_the_hook_decides_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let answer = ask_list(
            &dir.path().join("approvals.sock"),
            Provider::Claude,
            &hook_input("Bash"),
        )
        .await;
        assert_eq!(answer, None);
    }

    struct Listening {
        path: PathBuf,
        rx: mpsc::Receiver<Event>,
        open: watch::Sender<bool>,
        _file: SocketFile,
    }

    async fn listening(dir: &tempfile::TempDir) -> Listening {
        let path = dir.path().join("approvals.sock");
        let listener = Listener::bind(&path).await.unwrap().unwrap();
        let (tx, rx) = mpsc::channel(8);
        let (open, open_rx) = watch::channel(true);
        let _file = listener.serve(tx, |e| e, open_rx);
        Listening {
            path,
            rx,
            open,
            _file,
        }
    }

    #[tokio::test]
    async fn the_lists_answer_reaches_the_hook() {
        let dir = tempfile::tempdir().unwrap();
        let Listening {
            path,
            mut rx,
            open: _open,
            _file,
        } = listening(&dir).await;
        let hook = tokio::spawn({
            let path = path.clone();
            async move { ask_list(&path, Provider::Codex, &hook_input("Bash")).await }
        });
        let Some(Event::Asked(mut p)) = rx.recv().await else {
            panic!("no request");
        };
        p.hold();
        assert_eq!(p.key, SessionKey::new(Provider::Codex, "s1"));
        assert_eq!(p.description.headline, "Bash ls");
        p.answer(Answer::Deny);
        assert_eq!(hook.await.unwrap(), Some(Answer::Deny));
    }

    #[tokio::test]
    async fn a_request_the_list_gives_back_is_passed_at_once() {
        let dir = tempfile::tempdir().unwrap();
        let Listening {
            path,
            mut rx,
            open: _open,
            _file,
        } = listening(&dir).await;
        let hook = tokio::spawn({
            let path = path.clone();
            async move { ask_list(&path, Provider::Claude, &hook_input("Bash")).await }
        });
        let Some(Event::Asked(p)) = rx.recv().await else {
            panic!("no request");
        };
        // Never held: a session the list does not show, say.
        p.answer(Answer::Pass);
        assert_eq!(hook.await.unwrap(), Some(Answer::Pass));
    }

    #[tokio::test]
    async fn a_list_handed_to_a_session_passes_requests_back() {
        let dir = tempfile::tempdir().unwrap();
        let Listening {
            path,
            mut rx,
            open,
            _file,
        } = listening(&dir).await;
        let waiting = tokio::spawn({
            let path = path.clone();
            async move { ask_list(&path, Provider::Claude, &hook_input("Bash")).await }
        });
        let Some(Event::Asked(mut held)) = rx.recv().await else {
            panic!("no request");
        };
        held.hold();
        open.send_replace(false);
        assert_eq!(waiting.await.unwrap(), Some(Answer::Pass));
        assert!(!held.is_open());
        assert!(matches!(rx.recv().await, Some(Event::Withdrawn(id)) if id == held.id));
        // Asked while handed over: passed back without reaching the list.
        let later = ask_list(&path, Provider::Claude, &hook_input("Bash")).await;
        assert_eq!(later, Some(Answer::Pass));
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn a_hook_that_hangs_up_withdraws_its_request() {
        let dir = tempfile::tempdir().unwrap();
        let Listening {
            path,
            mut rx,
            open: _open,
            _file,
        } = listening(&dir).await;
        let mut stream = UnixStream::connect(&path).await.unwrap();
        let mut line = serde_json::to_vec(&Request {
            provider: Provider::Claude,
            session_id: "s1".into(),
            tool_name: "Bash".into(),
            tool_input: json!({ "command": "ls" }),
        })
        .unwrap();
        line.push(b'\n');
        stream.write_all(&line).await.unwrap();
        let Some(Event::Asked(mut p)) = rx.recv().await else {
            panic!("no request");
        };
        p.hold();
        drop(stream);
        let Some(Event::Withdrawn(id)) = rx.recv().await else {
            panic!("not withdrawn");
        };
        assert_eq!(id, p.id);
    }

    #[tokio::test]
    async fn a_hook_that_hangs_up_before_the_list_takes_it_withdraws_it() {
        let dir = tempfile::tempdir().unwrap();
        let Listening {
            path,
            mut rx,
            open: _open,
            _file,
        } = listening(&dir).await;
        let mut stream = UnixStream::connect(&path).await.unwrap();
        let mut line = serde_json::to_vec(&Request {
            provider: Provider::Claude,
            session_id: "s1".into(),
            tool_name: "Bash".into(),
            tool_input: json!({ "command": "ls" }),
        })
        .unwrap();
        line.push(b'\n');
        stream.write_all(&line).await.unwrap();
        // Still in the event queue, not yet taken, when the session gives up.
        let Some(Event::Asked(p)) = rx.recv().await else {
            panic!("no request");
        };
        drop(stream);
        let Some(Event::Withdrawn(id)) = rx.recv().await else {
            panic!("not withdrawn");
        };
        assert_eq!(id, p.id);
    }

    #[tokio::test]
    async fn questions_are_left_to_the_session() {
        let dir = tempfile::tempdir().unwrap();
        let Listening {
            path,
            mut rx,
            open: _open,
            _file,
        } = listening(&dir).await;
        let answer = ask_list(&path, Provider::Claude, &hook_input("AskUserQuestion")).await;
        assert_eq!(answer, None);
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn a_list_that_does_not_take_the_request_is_not_waited_on() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("approvals.sock");
        // Listening but never answering, like a suspended list.
        let _mute = UnixListener::bind(&path).unwrap();
        let answer = ask_list(&path, Provider::Claude, &hook_input("Bash")).await;
        assert_eq!(answer, None);
    }

    #[tokio::test]
    async fn a_large_request_does_not_wait_on_a_list_that_does_not_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("approvals.sock");
        let _mute = UnixListener::bind(&path).unwrap();
        let input = serde_json::to_vec(&json!({
            "session_id": "s1", "tool_name": "Write",
            "tool_input": { "file_path": "/w/a", "content": "x".repeat(900_000) },
        }))
        .unwrap();
        let started = std::time::Instant::now();
        assert_eq!(ask_list(&path, Provider::Claude, &input).await, None);
        assert!(started.elapsed() < HELD_TIMEOUT * 2);
    }

    #[tokio::test]
    async fn a_list_leaves_a_socket_it_did_not_make() {
        let dir = tempfile::tempdir().unwrap();
        let Listening {
            path,
            open: _open,
            _file,
            ..
        } = listening(&dir).await;
        std::fs::remove_file(&path).unwrap();
        let other = std::os::unix::net::UnixListener::bind(&path).unwrap();
        drop(_file);
        assert!(path.exists());
        drop(other);
    }

    #[tokio::test]
    async fn a_second_list_leaves_the_socket_to_the_first() {
        let dir = tempfile::tempdir().unwrap();
        let Listening {
            path,
            open: _open,
            _file,
            ..
        } = listening(&dir).await;
        assert!(Listener::bind(&path).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn a_stale_socket_is_replaced_and_a_file_is_not() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("approvals.sock");
        drop(std::os::unix::net::UnixListener::bind(&path).unwrap());
        assert!(Listener::bind(&path).await.unwrap().is_some());

        let file = dir.path().join("not-a-socket");
        std::fs::write(&file, "keep").unwrap();
        assert!(Listener::bind(&file).await.is_err());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "keep");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_socket_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let Listening {
            path,
            open: _open,
            _file,
            ..
        } = listening(&dir).await;
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}
