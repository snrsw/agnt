//! Codex adapter.
//!
//! Codex has no scriptable session listing: `codex agents` is itself a TUI.
//! So discovery uses a **read-only history reader** over
//! `~/.codex/sessions/**/rollout-*.jsonl`, whose first line is a
//! `session_meta` record. This comment states that choice and the format it
//! reads.
//!
//! A rollout file says a conversation existed, never that it is running now.
//! Running state comes from the Codex daemon instead: interactive `codex`
//! runs its threads in a shared local App Server unless given `--no-daemon`,
//! and agnt asks it over its control socket (`codex_app`). That covers:
//!
//! - `observe`: the status of each thread the daemon has loaded. Discovery
//!   overlays it on the history rows, and the refresh timer polls it alone.
//!   A thread the daemon has not loaded stays Unknown, never Stopped: a
//!   `--no-daemon` terminal may be running it.
//! - `attach`: `codex resume <id>`, which rejoins a thread the daemon has
//!   loaded. Only offered while it is loaded, since resuming one that runs
//!   somewhere else could run the conversation twice.
//! - `stop`: interrupts the current turn (`turn/interrupt`). Codex has no
//!   stable way to close a thread, so the session stays open.
//!
//! agnt never starts the daemon. With no daemon, rows stay Unknown and
//! attach and stop say why they cannot act.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::Deserialize;

use super::codex_app::{self, AppServerError, Limits};
use super::process::{find_in_path, run, version_of};
use super::{
    Adapter, AdapterError, AttachPlan, Discovery, ReplyOutcome, ReplyRequest, RuntimeUpdate, StartOutcome,
    StartRequest, StopResult,
};
use crate::model::{
    Capabilities, Operation, Origin, Provider, Runtime, RuntimeHandle, RuntimeState, Session, SessionKey,
    Support, text,
};
use crate::transcript::{self, Turn};

/// Tools whose permission prompt only the session can answer, because
/// approving needs more than allow or deny. None is known for Codex; see
/// `claude::ASKED_IN_SESSION`.
pub const ASKED_IN_SESSION: [&str; 0] = [];

/// A command Codex sends as its argument vector, written as a shell would
/// need it typed, so `["rm", "a b"]` does not read as removing two files.
pub fn command_line(argv: &[serde_json::Value]) -> String {
    argv.iter()
        .map(|p| match p.as_str() {
            Some(s) => shell_quote(s),
            None => p.to_string(),
        })
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn shell_quote(arg: &str) -> String {
    let plain = !arg.is_empty()
        && arg
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./=:,+@%".contains(c));
    if plain {
        arg.to_string()
    } else {
        format!("'{}'", arg.replace('\'', r"'\''"))
    }
}
pub const BINARY: &str = "codex";

/// Why attach refuses a thread the daemon has not loaded. Resuming it could
/// run the conversation a second time, next to a `--no-daemon` terminal.
pub const NOT_IN_DAEMON_REASON: &str = "this thread is not running in the Codex daemon, so there is nothing to attach to; \
     if it runs in another terminal, switch there, otherwise resume it";

/// What observe, attach and stop mean for Codex, as `agnt doctor` says it.
pub const OBSERVE_NOTE: &str = "through the Codex daemon; sessions it does not run stay Unknown";
pub const ATTACH_NOTE: &str = "only while the Codex daemon runs the session";
pub const STOP_NOTE: &str = "interrupts the current turn; the session stays open";

/// Why stop cannot act on a thread the daemon does not hold.
pub const STOP_NOT_IN_DAEMON_REASON: &str =
    "this thread is not running in the Codex daemon; interrupt it in the terminal it runs in";

/// What a reply means for Codex, as `agnt doctor` says it.
pub const REPLY_NOTE: &str = "only while the Codex daemon runs the session";

/// Why a reply cannot go to a thread the daemon does not hold. Resuming it
/// to send the text could run it next to a `--no-daemon` terminal.
pub const REPLY_NOT_IN_DAEMON_REASON: &str = "this thread is not running in the Codex daemon; \
     if it runs in another terminal, reply there, otherwise resume it (Enter on an empty prompt)";

/// Why a reply is refused while the thread waits on an answer.
pub const REPLY_WAITING_REASON: &str = "it is waiting on an approval or an answer; answer its request first";

/// Why `preview` is unsupported: the rollout transcript is read for the
/// conversation pane (`conversation`), and no row excerpt is taken from it.
pub const PREVIEW_REASON: &str =
    "no row excerpt is taken; the transcript is read for the conversation pane only";

const READ_TIMEOUT: Duration = Duration::from_secs(10);
const DELETE_TIMEOUT: Duration = Duration::from_secs(30);

/// How far back the history reader looks.
///
/// "Saved past sessions" is not "every conversation ever had". Codex keeps
/// rollout files indefinitely, and on the machine this was built against 41 of
/// 46 were more than four months old — finished work, not work anyone is going
/// back to. The list is for returning to what you left, so it stops at a month
/// and says how many it passed over. `codex resume` remains the way to reach
/// anything older.
pub const HISTORY_WINDOW_DAYS: i64 = 30;

/// The `session_meta` record that opens every rollout file.
#[derive(Debug, Clone, Deserialize)]
struct RolloutLine {
    #[serde(rename = "type")]
    kind: String,
    payload: SessionMeta,
}

#[derive(Debug, Clone, Deserialize)]
struct SessionMeta {
    /// The conversation (thread) id that `codex resume` takes.
    session_id: Option<String>,
    /// This rollout's own id. Used when `session_id` is missing.
    id: Option<String>,
    cwd: Option<PathBuf>,
    timestamp: Option<DateTime<Utc>>,
    #[serde(default)]
    originator: Option<String>,
    /// `"cli"`, `"exec"`, `"vscode"`, or `{"subagent": ...}` for a nested run.
    #[serde(default)]
    source: Option<serde_json::Value>,
}

impl SessionMeta {
    fn thread_id(&self) -> Option<&str> {
        self.session_id.as_deref().or(self.id.as_deref())
    }

    /// A subagent rollout belongs to another session's turn, not to the user's
    /// list of conversations.
    fn is_subagent(&self) -> bool {
        self.source
            .as_ref()
            .and_then(|s| s.as_object())
            .is_some_and(|o| o.contains_key("subagent"))
    }
}

/// One line of `~/.codex/session_index.jsonl`, which names threads.
#[derive(Debug, Clone, Deserialize)]
struct IndexLine {
    id: String,
    thread_name: Option<String>,
}

#[derive(Debug, Clone)]
pub struct CodexAdapter {
    binary: Option<PathBuf>,
    home: Option<PathBuf>,
    window: chrono::Duration,
    limits: Limits,
}

impl CodexAdapter {
    pub fn detect() -> Self {
        Self {
            binary: find_in_path(BINARY),
            home: default_codex_home(),
            window: chrono::Duration::days(HISTORY_WINDOW_DAYS),
            limits: Limits::DEFAULT,
        }
    }

    /// A given binary and no Codex home, so nothing of this machine's
    /// `~/.codex` is read and its daemon is never reached; `with_home` sets
    /// one.
    pub fn with_binary(path: impl Into<PathBuf>) -> Self {
        Self {
            binary: Some(path.into()),
            home: None,
            window: chrono::Duration::days(HISTORY_WINDOW_DAYS),
            limits: Limits::DEFAULT,
        }
    }

    /// Wait on the daemon for less, for tests.
    pub fn with_limits(mut self, limits: Limits) -> Self {
        self.limits = limits;
        self
    }

    /// Point the history reader, and the daemon socket looked for under it,
    /// at a different `~/.codex`, for tests.
    pub fn with_home(mut self, home: impl Into<PathBuf>) -> Self {
        self.home = Some(home.into());
        self
    }

    /// Widen or narrow how far back history is read.
    pub fn with_window(mut self, window: chrono::Duration) -> Self {
        self.window = window;
        self
    }

    fn unsupported(&self, operation: Operation, reason: &str) -> AdapterError {
        AdapterError::Unsupported {
            provider: Provider::Codex,
            operation,
            reason: match &self.binary {
                None => format!("`{BINARY}` not found in PATH"),
                Some(_) => reason.to_string(),
            },
        }
    }

    fn bin(&self, operation: Operation) -> Result<&Path, AdapterError> {
        self.binary.as_deref().ok_or(AdapterError::Unsupported {
            provider: Provider::Codex,
            operation,
            reason: format!("`{BINARY}` not found in PATH"),
        })
    }

    /// A connection to this home's daemon, or `None` when there is no
    /// daemon to talk to. Never starts one.
    async fn daemon(
        &self,
        operation: Operation,
    ) -> Result<Option<codex_app::Connection<tokio::net::UnixStream>>, AdapterError> {
        let Some(home) = self.home.as_deref() else {
            return Ok(None);
        };
        match codex_app::connect(&codex_app::socket_path(home), home, self.limits).await {
            Ok(conn) => Ok(Some(conn)),
            Err(AppServerError::NoDaemon(_)) => Ok(None),
            Err(e) => Err(self.daemon_error(operation, e)),
        }
    }

    fn daemon_error(&self, operation: Operation, e: AppServerError) -> AdapterError {
        match e {
            AppServerError::Unsupported(reason) => self.unsupported(operation, &reason),
            AppServerError::Timeout { method, limit } => AdapterError::Timeout {
                command: format!("codex daemon {method}"),
                timeout_ms: limit.as_millis() as u64,
            },
            e => AdapterError::Io(std::io::Error::other(format!("Codex daemon: {e}"))),
        }
    }

    /// The daemon's connection and whether it holds `key`'s thread, or
    /// `None` when there is no daemon.
    async fn daemon_holding(
        &self,
        key: &SessionKey,
        operation: Operation,
    ) -> Result<Option<(codex_app::Connection<tokio::net::UnixStream>, bool)>, AdapterError> {
        let Some(mut conn) = self.daemon(operation).await? else {
            return Ok(None);
        };
        let loaded = conn
            .loaded_threads()
            .await
            .map_err(|e| self.daemon_error(operation, e))?;
        let holds = loaded.contains(&key.native_session_id);
        Ok(Some((conn, holds)))
    }

    /// The state the daemon reports for each of `keys` it has loaded, or
    /// `None` when there is no daemon. A thread that unloads between the
    /// listing and its read is skipped, not an error.
    async fn observe_daemon(&self, keys: &[SessionKey]) -> Result<Option<Vec<RuntimeUpdate>>, AdapterError> {
        let Some(mut conn) = self.daemon(Operation::Observe).await? else {
            return Ok(None);
        };
        let loaded = conn
            .loaded_threads()
            .await
            .map_err(|e| self.daemon_error(Operation::Observe, e))?;
        let server = self
            .home
            .as_deref()
            .map(|h| codex_app::socket_path(h).display().to_string())
            .unwrap_or_default();
        let mut updates = Vec::new();
        for key in keys {
            let id = &key.native_session_id;
            if key.provider != Provider::Codex || !loaded.contains(id) {
                continue;
            }
            let view = match conn.read_thread(id).await {
                Ok(view) => view,
                Err(AppServerError::Rpc { .. }) => continue,
                Err(e) => return Err(self.daemon_error(Operation::Observe, e)),
            };
            let Some(state) = view.status.runtime_state() else {
                continue;
            };
            let mut runtime = Runtime::observed(
                state,
                format!("codex daemon thread/read: {}", view.status.describe()),
                Utc::now(),
            );
            runtime.handle = Some(RuntimeHandle::CodexThread {
                server: server.clone(),
                thread_id: id.clone(),
            });
            updates.push(RuntimeUpdate {
                key: key.clone(),
                runtime,
            });
        }
        conn.close().await;
        Ok(Some(updates))
    }
}

pub fn default_codex_home() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("CODEX_HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(dir));
    }
    std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".codex"))
}

/// Read every rollout file's opening `session_meta` line and fold them into one
/// session per thread, keeping the most recent timestamp.
///
/// Only the first line of each file is read, so cost grows with the number of
/// conversations rather than their length.
pub fn read_history(home: &Path, cutoff: Option<DateTime<Utc>>) -> (Vec<Session>, usize) {
    let titles = read_titles(home);
    let mut newest: BTreeMap<String, (DateTime<Utc>, SessionMeta)> = BTreeMap::new();

    for path in rollout_files(&home.join("sessions")) {
        let Some(meta) = read_session_meta(&path) else {
            continue;
        };
        if meta.is_subagent() {
            continue;
        }
        let Some(id) = meta.thread_id().map(str::to_string) else {
            continue;
        };
        let at = meta.timestamp.unwrap_or_else(Utc::now);
        match newest.get(&id) {
            Some((seen, _)) if *seen >= at => {}
            _ => {
                newest.insert(id, (at, meta));
            }
        }
    }

    // Age out whole conversations, after folding their rollouts together, so a
    // thread is judged by when it was last touched rather than by when some
    // fork of it started.
    let mut older = 0usize;
    if let Some(cutoff) = cutoff {
        newest.retain(|_, (at, _)| {
            let keep = *at >= cutoff;
            if !keep {
                older += 1;
            }
            keep
        });
    }

    let sessions = newest
        .into_iter()
        .map(|(id, (at, meta))| {
            let key = SessionKey::new(Provider::Codex, &id);
            let cwd = meta.cwd.clone().unwrap_or_else(|| PathBuf::from("."));
            let mut s = Session::new(key, cwd);
            s.title = titles
                .get(&id)
                .map(|t| text::sanitize(t))
                .filter(|t| !t.is_empty());
            s.origin = Origin::History;
            s.last_activity_at = Some(at);
            s.runtime = Runtime {
                state: RuntimeState::Unknown,
                handle: None,
                evidence: format!(
                    "codex history file ({}); not seen running in the Codex daemon",
                    meta.originator.as_deref().unwrap_or("unknown originator")
                ),
                observed_at: Some(Utc::now()),
                last_known_state: None,
            };
            s
        })
        .collect();
    (sessions, older)
}

/// `session_index.jsonl` maps a thread id to its name. Later lines win, since
/// a rename appends rather than rewrites.
fn read_titles(home: &Path) -> BTreeMap<String, String> {
    let mut titles = BTreeMap::new();
    let Ok(text) = std::fs::read_to_string(home.join("session_index.jsonl")) else {
        return titles;
    };
    for line in text.lines() {
        if let Ok(entry) = serde_json::from_str::<IndexLine>(line)
            && let Some(name) = entry.thread_name
        {
            titles.insert(entry.id, name);
        }
    }
    titles
}

/// `sessions/<year>/<month>/<day>/rollout-*.jsonl`, walked without following
/// symlinks out of the tree.
fn rollout_files(sessions: &Path) -> Vec<PathBuf> {
    fn walk(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
        if depth > 4 {
            return;
        }
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            match entry.file_type() {
                Ok(t) if t.is_dir() => walk(&path, depth + 1, out),
                Ok(t) if t.is_file() => {
                    let name = entry.file_name();
                    let name = name.to_string_lossy();
                    if name.starts_with("rollout-") && name.ends_with(".jsonl") {
                        out.push(path);
                    }
                }
                _ => {}
            }
        }
    }
    let mut out = Vec::new();
    walk(sessions, 0, &mut out);
    out
}

/// The newest non-subagent rollout of a thread. A thread forked or resumed
/// has several; the newest holds the turns most recently added.
fn rollout_for(home: &Path, thread_id: &str) -> Option<PathBuf> {
    rollout_files(&home.join("sessions"))
        .into_iter()
        .filter_map(|p| read_session_meta(&p).map(|m| (p, m)))
        .filter(|(_, m)| !m.is_subagent() && m.thread_id() == Some(thread_id))
        .max_by_key(|(_, m)| m.timestamp)
        .map(|(p, _)| p)
}

fn read_session_meta(path: &Path) -> Option<SessionMeta> {
    use std::io::{BufRead, BufReader};
    let file = std::fs::File::open(path).ok()?;
    let mut first = String::new();
    BufReader::new(file).read_line(&mut first).ok()?;
    let line: RolloutLine = serde_json::from_str(first.trim()).ok()?;
    (line.kind == "session_meta").then_some(line.payload)
}

#[async_trait]
impl Adapter for CodexAdapter {
    fn provider(&self) -> Provider {
        Provider::Codex
    }

    fn binary(&self) -> Option<&Path> {
        self.binary.as_deref()
    }

    async fn version(&self) -> Result<String, AdapterError> {
        version_of(self.binary.as_deref(), BINARY).await
    }

    async fn capabilities(&self) -> Capabilities {
        if self.binary.is_none() {
            return Capabilities::none(format!("`{BINARY}` not found in PATH"));
        }
        // Observe, attach and stop go through the daemon, which starts
        // lazily and comes and goes, so a probe made here would go stale.
        // They are supported whenever Codex is installed, and each call says
        // what it found: with no daemon, rows stay Unknown and attach and
        // stop refuse with a reason.
        Capabilities {
            discover: Support::Supported,
            observe: Support::supported_as(OBSERVE_NOTE),
            preview: Support::unsupported(PREVIEW_REASON),
            start: Support::Supported,
            attach: Support::supported_as(ATTACH_NOTE),
            resume: Support::Supported,
            reply: Support::supported_as(REPLY_NOTE),
            stop: Support::supported_as(STOP_NOTE),
            delete: Support::Supported,
        }
    }

    async fn discover(&self) -> Result<Discovery, AdapterError> {
        let Some(home) = self.home.clone() else {
            return Err(self.unsupported(Operation::Discover, "no CODEX_HOME or HOME to read"));
        };
        let cutoff = Some(Utc::now() - self.window);
        // Blocking file walk, kept off the runtime's async workers.
        let (sessions, older) = tokio::time::timeout(
            READ_TIMEOUT,
            tokio::task::spawn_blocking(move || read_history(&home, cutoff)),
        )
        .await
        .map_err(|_| AdapterError::Timeout {
            command: "codex history read".into(),
            timeout_ms: READ_TIMEOUT.as_millis() as u64,
        })?
        .map_err(|e| AdapterError::CliFailed {
            command: "codex history read".into(),
            status: "join error".into(),
            stderr: e.to_string(),
        })?;
        let mut sessions = sessions;

        // Overlay what the daemon says is running. Its absence or failure
        // leaves the rows as history and only changes the note: the files
        // were read either way.
        let keys: Vec<SessionKey> = sessions.iter().map(|s| s.key.clone()).collect();
        let live = match self.observe_daemon(&keys).await {
            Ok(Some(updates)) => {
                let running = updates.len();
                for u in updates {
                    if let Some(s) = sessions.iter_mut().find(|s| s.key == u.key) {
                        s.runtime = u.runtime;
                    }
                }
                format!("{running} running in the Codex daemon")
            }
            Ok(None) => "no Codex daemon running, so running state is unconfirmed".to_string(),
            Err(e) => format!("running state unconfirmed: {e}"),
        };

        // The scope has to be visible: a reader that silently drops rows is
        // indistinguishable from one that failed.
        let days = self.window.num_days();
        let note = if older > 0 {
            format!(
                "{} conversations from the last {days}d ({older} older not read); {live}",
                sessions.len()
            )
        } else {
            format!("{} conversations from the last {days}d; {live}", sessions.len())
        };
        Ok(Discovery {
            sessions,
            scope_note: note,
            complete: true,
        })
    }

    /// No daemon is an empty answer, not an error: nothing runs there, and
    /// nothing is said about threads it does not hold.
    async fn observe(&self, keys: &[SessionKey]) -> Result<Vec<RuntimeUpdate>, AdapterError> {
        self.bin(Operation::Observe)?;
        Ok(self.observe_daemon(keys).await?.unwrap_or_default())
    }

    fn polls_by_observe(&self) -> bool {
        true
    }

    async fn preview(&self, _key: &SessionKey, _max_chars: usize) -> Result<Option<String>, AdapterError> {
        Err(self.unsupported(Operation::Preview, PREVIEW_REASON))
    }

    /// Codex only starts interactively, so the terminal is handed to it and
    /// the new conversation is picked up by the next discovery. No identity is
    /// invented in the meantime.
    async fn conversation(&self, key: &SessionKey, max_turns: usize) -> Result<Vec<Turn>, AdapterError> {
        let Some(home) = self.home.clone() else {
            return Ok(Vec::new());
        };
        let id = key.native_session_id.clone();
        let read = tokio::task::spawn_blocking(move || match rollout_for(&home, &id) {
            Some(path) => transcript::read_tail(&path, transcript::parse_codex, max_turns),
            None => Ok(Vec::new()),
        });
        Ok(read.await.map_err(std::io::Error::other)??)
    }

    async fn start(&self, req: StartRequest) -> Result<StartOutcome, AdapterError> {
        let bin = self.bin(Operation::Start)?;
        let mut args = Vec::new();
        if let Some(prompt) = req.prompt.as_deref().map(str::trim).filter(|p| !p.is_empty()) {
            args.push(prompt.to_string());
        }
        Ok(StartOutcome::Interactive(AttachPlan {
            program: bin.to_path_buf(),
            args,
            cwd: Some(req.cwd),
            note: "Codex starts interactively. Leave it when you are done and the session joins the list."
                .into(),
        }))
    }

    /// `codex resume <id>` rejoins a thread the daemon has loaded instead of
    /// running it again, so it attaches, but only once the daemon confirms
    /// it holds the thread. Anything else is refused, never resumed.
    async fn attach(&self, key: &SessionKey) -> Result<AttachPlan, AdapterError> {
        let bin = self.bin(Operation::Attach)?.to_path_buf();
        let Some((mut conn, true)) = self.daemon_holding(key, Operation::Attach).await? else {
            return Err(self.unsupported(Operation::Attach, NOT_IN_DAEMON_REASON));
        };
        let id = key.native_session_id.clone();
        // The thread's own directory, as the daemon has it, so Codex opens
        // where the conversation is filed.
        let cwd = conn.read_thread(&id).await.ok().and_then(|v| v.cwd);
        conn.close().await;
        Ok(AttachPlan {
            program: bin,
            args: vec!["resume".into(), id],
            cwd,
            note: "Rejoining the thread running in the Codex daemon. Quit Codex to come back to the list; the thread stays in the daemon.".into(),
        })
    }

    async fn resume(&self, key: &SessionKey, cwd: &Path) -> Result<AttachPlan, AdapterError> {
        let bin = self.bin(Operation::Resume)?;
        Ok(AttachPlan {
            program: bin.to_path_buf(),
            args: vec!["resume".into(), key.native_session_id.clone()],
            cwd: Some(cwd.to_path_buf()),
            note: "Reopening the saved conversation. Codex cannot say whether this thread is still running elsewhere, so check before you send a turn.".into(),
        })
    }

    /// Send the text through the daemon: a new turn on an idle thread, or
    /// more input for the turn in progress. A thread the daemon does not
    /// hold is refused rather than resumed, and so is one waiting on an
    /// approval or an answer, which the text would not give.
    async fn reply(&self, key: &SessionKey, req: ReplyRequest) -> Result<ReplyOutcome, AdapterError> {
        self.bin(Operation::Reply)?;
        let Some((mut conn, true)) = self.daemon_holding(key, Operation::Reply).await? else {
            return Err(self.unsupported(Operation::Reply, REPLY_NOT_IN_DAEMON_REASON));
        };
        let id = key.native_session_id.as_str();
        let text = req.text.trim();
        let fail = |e| self.daemon_error(Operation::Reply, e);
        let status = conn.read_thread(id).await.map_err(fail)?.status;
        let sent = match status.runtime_state() {
            Some(RuntimeState::WaitingApproval | RuntimeState::WaitingInput) => {
                Err(self.unsupported(Operation::Reply, REPLY_WAITING_REASON))
            }
            Some(RuntimeState::Idle | RuntimeState::Running) => {
                match conn.active_turn(id).await.map_err(fail)? {
                    Some(turn) => conn
                        .steer(id, &turn, text)
                        .await
                        .map_err(fail)
                        .map(|()| format!("added to turn {turn}, which Codex is working on")),
                    None => conn
                        .start_turn(id, text)
                        .await
                        .map_err(fail)
                        .map(|()| "sent; Codex is working on it".to_string()),
                }
            }
            _ => Err(self.unsupported(
                Operation::Reply,
                &format!("the Codex daemon reports the thread as {}", status.describe()),
            )),
        };
        conn.close().await;
        sent.map(|note| ReplyOutcome::Sent { note })
    }

    /// Interrupt the turn in progress. The session stays open: Codex has no
    /// stable way to close a thread. The daemon answers once the turn has
    /// ended, which can take longer than agnt waits, so a timeout after the
    /// interrupt was sent is reported as requested, not as a failure.
    async fn stop(&self, key: &SessionKey) -> Result<StopResult, AdapterError> {
        self.bin(Operation::Stop)?;
        let Some((mut conn, true)) = self.daemon_holding(key, Operation::Stop).await? else {
            return Err(self.unsupported(Operation::Stop, STOP_NOT_IN_DAEMON_REASON));
        };
        let id = &key.native_session_id;
        let turn = match conn.active_turn(id).await {
            Ok(turn) => turn,
            Err(e) => return Err(self.daemon_error(Operation::Stop, e)),
        };
        let Some(turn) = turn else {
            conn.close().await;
            return Ok(StopResult::NothingRunning {
                note: "no turn is running in the Codex daemon; the session stays open".into(),
            });
        };
        let result = match conn.interrupt(id, &turn).await {
            Ok(()) => Ok(StopResult::Interrupted {
                note: format!("interrupted turn {turn}; the session stays open"),
            }),
            Err(AppServerError::Timeout { .. }) => Ok(StopResult::Requested {
                note: format!(
                    "asked Codex to interrupt turn {turn}; it has not confirmed the turn ended yet. The session stays open"
                ),
            }),
            Err(e) => Err(self.daemon_error(Operation::Stop, e)),
        };
        conn.close().await;
        result
    }

    /// `--force` skips Codex's own prompt: agnt has already asked, and the
    /// CLI runs with no terminal to ask on. Unlike Claude's delete, nothing
    /// is stopped first: delete does not depend on the daemon or on
    /// interrupting a turn.
    async fn delete(&self, key: &SessionKey) -> Result<(), AdapterError> {
        let bin = self.bin(Operation::Delete)?;
        run(
            bin,
            &["delete", "--force", &key.native_session_id],
            None,
            DELETE_TIMEOUT,
        )
        .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_rollout(dir: &Path, name: &str, body: &str) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join(name), body).unwrap();
    }

    /// A rollout timestamp `d` days before now.
    fn days_ago(d: i64) -> String {
        (Utc::now() - chrono::Duration::days(d))
            .format("%Y-%m-%dT%H:%M:%SZ")
            .to_string()
    }

    /// Shape captured from a real rollout file on 2026-09-16, codex-cli 0.154.0.
    fn meta_line(session_id: &str, cwd: &str, ts: &str, source: &str) -> String {
        format!(
            r#"{{"timestamp":"{ts}","type":"session_meta","payload":{{"session_id":"{session_id}","id":"{session_id}","cwd":"{cwd}","timestamp":"{ts}","originator":"codex-tui","cli_version":"0.154.0","source":{source}}}}}
{{"timestamp":"{ts}","type":"event_msg","payload":{{"type":"task_started"}}}}
"#
        )
    }

    fn home_with(files: &[(&str, String)], index: Option<&str>) -> tempfile::TempDir {
        let home = tempfile::tempdir().unwrap();
        let day = home.path().join("sessions/2026/09/16");
        for (name, body) in files {
            write_rollout(&day, name, body);
        }
        if let Some(index) = index {
            std::fs::write(home.path().join("session_index.jsonl"), index).unwrap();
        }
        home
    }

    #[test]
    fn reads_thread_id_cwd_and_time_from_the_first_line() {
        let home = home_with(
            &[(
                "rollout-2026-09-16T10-00-00-aaa.jsonl",
                meta_line(
                    "01a07697-25db-7b01-ad8b-1aa4ce86c953",
                    "/Users/me/src/api",
                    "2026-09-16T10:00:00Z",
                    "\"cli\"",
                ),
            )],
            Some(r#"{"id":"01a07697-25db-7b01-ad8b-1aa4ce86c953","thread_name":"Update the PRV version"}"#),
        );
        let (sessions, _) = read_history(home.path(), None);
        assert_eq!(sessions.len(), 1);
        let s = &sessions[0];
        assert_eq!(s.key.native_session_id, "01a07697-25db-7b01-ad8b-1aa4ce86c953");
        assert_eq!(s.cwd, PathBuf::from("/Users/me/src/api"));
        assert_eq!(s.title.as_deref(), Some("Update the PRV version"));
        // A file proves the conversation existed, never that it is running.
        assert_eq!(s.runtime.state, RuntimeState::Unknown);
    }

    #[test]
    fn several_rollouts_of_one_thread_collapse_to_the_newest() {
        let id = "01a07697-25db-7b01-ad8b-1aa4ce86c953";
        let home = home_with(
            &[
                (
                    "rollout-a.jsonl",
                    meta_line(id, "/old/path", "2026-09-16T10:00:00Z", "\"cli\""),
                ),
                (
                    "rollout-b.jsonl",
                    meta_line(id, "/new/path", "2026-09-16T12:00:00Z", "\"cli\""),
                ),
                (
                    "rollout-c.jsonl",
                    meta_line(id, "/mid/path", "2026-09-16T11:00:00Z", "\"cli\""),
                ),
            ],
            None,
        );
        let (sessions, _) = read_history(home.path(), None);
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].cwd, PathBuf::from("/new/path"));
    }

    #[test]
    fn subagent_rollouts_are_not_listed_as_conversations() {
        let home = home_with(
            &[
                (
                    "rollout-user.jsonl",
                    meta_line(
                        "11111111-1111-1111-1111-111111111111",
                        "/a",
                        "2026-09-16T10:00:00Z",
                        "\"cli\"",
                    ),
                ),
                (
                    "rollout-guardian.jsonl",
                    meta_line(
                        "22222222-2222-2222-2222-222222222222",
                        "/b",
                        "2026-09-16T10:00:00Z",
                        r#"{"subagent":{"other":"guardian"}}"#,
                    ),
                ),
            ],
            None,
        );
        let (sessions, _) = read_history(home.path(), None);
        assert_eq!(sessions.len(), 1);
        assert!(sessions[0].key.native_session_id.starts_with("1111"));
    }

    #[test]
    fn a_broken_or_foreign_file_is_skipped_not_fatal() {
        let home = home_with(
            &[
                (
                    "rollout-ok.jsonl",
                    meta_line(
                        "33333333-3333-3333-3333-333333333333",
                        "/a",
                        "2026-09-16T10:00:00Z",
                        "\"cli\"",
                    ),
                ),
                ("rollout-truncated.jsonl", "{\"type\":\"session_m".to_string()),
                ("rollout-empty.jsonl", String::new()),
                (
                    "rollout-other.jsonl",
                    "{\"type\":\"event_msg\",\"payload\":{}}\n".to_string(),
                ),
                (
                    "not-a-rollout.jsonl",
                    meta_line(
                        "44444444-4444-4444-4444-444444444444",
                        "/c",
                        "2026-09-16T10:00:00Z",
                        "\"cli\"",
                    ),
                ),
            ],
            None,
        );
        let (sessions, _) = read_history(home.path(), None);
        assert_eq!(sessions.len(), 1);
        assert!(sessions[0].key.native_session_id.starts_with("3333"));
    }

    /// Codex keeps rollout files forever. The list is for work you might go
    /// back to, so old conversations are left out — and counted, because a
    /// reader that silently drops rows cannot be told from one that failed.
    #[test]
    fn conversations_older_than_the_window_are_left_out_and_counted() {
        let recent = days_ago(3);
        let stale = days_ago(200);

        let home = home_with(
            &[
                (
                    "rollout-recent.jsonl",
                    meta_line("11111111-1111-1111-1111-111111111111", "/a", &recent, "\"cli\""),
                ),
                (
                    "rollout-old-a.jsonl",
                    meta_line("22222222-2222-2222-2222-222222222222", "/b", &stale, "\"cli\""),
                ),
                (
                    "rollout-old-b.jsonl",
                    meta_line("33333333-3333-3333-3333-333333333333", "/c", &stale, "\"cli\""),
                ),
            ],
            None,
        );

        let cutoff = Some(Utc::now() - chrono::Duration::days(30));
        let (sessions, older) = read_history(home.path(), cutoff);
        assert_eq!(sessions.len(), 1);
        assert!(sessions[0].key.native_session_id.starts_with("1111"));
        assert_eq!(older, 2);

        // Without a cutoff nothing is dropped, which is what tests and a
        // widened window rely on.
        let (all, older) = read_history(home.path(), None);
        assert_eq!(all.len(), 3);
        assert_eq!(older, 0);
    }

    /// A conversation is judged by when it was last touched, not by when some
    /// earlier fork of it started.
    #[test]
    fn a_thread_touched_recently_survives_an_old_first_rollout() {
        let id = "44444444-4444-4444-4444-444444444444";
        let home = home_with(
            &[
                (
                    "rollout-first.jsonl",
                    meta_line(id, "/old", &days_ago(200), "\"cli\""),
                ),
                (
                    "rollout-latest.jsonl",
                    meta_line(id, "/new", &days_ago(2), "\"cli\""),
                ),
            ],
            None,
        );
        let (sessions, older) = read_history(home.path(), Some(Utc::now() - chrono::Duration::days(30)));
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].cwd, PathBuf::from("/new"));
        assert_eq!(older, 0);
    }

    #[tokio::test]
    async fn the_scope_note_says_what_was_left_out() {
        let home = home_with(
            &[
                (
                    "rollout-a.jsonl",
                    meta_line(
                        "55555555-5555-5555-5555-555555555555",
                        "/a",
                        &days_ago(1),
                        "\"cli\"",
                    ),
                ),
                (
                    "rollout-b.jsonl",
                    meta_line(
                        "66666666-6666-6666-6666-666666666666",
                        "/b",
                        &days_ago(300),
                        "\"cli\"",
                    ),
                ),
            ],
            None,
        );
        let a = CodexAdapter::with_binary("/usr/bin/true").with_home(home.path());
        let d = a.discover().await.unwrap();
        assert!(d.scope_note.contains("1 older not read"), "{}", d.scope_note);
        assert!(d.scope_note.contains("last 30d"), "{}", d.scope_note);
    }

    #[test]
    fn a_missing_codex_home_reads_as_empty() {
        let dir = tempfile::tempdir().unwrap();
        assert!(read_history(&dir.path().join("nope"), None).0.is_empty());
    }

    #[tokio::test]
    async fn start_hands_over_the_terminal_with_the_prompt_and_cwd() {
        let a = CodexAdapter::with_binary("/usr/bin/true");
        let outcome = a
            .start(StartRequest {
                operation_id: "op".into(),
                cwd: "/Users/me/src/api".into(),
                prompt: Some("  fix the flaky test  ".into()),
            })
            .await
            .unwrap();
        match outcome {
            StartOutcome::Interactive(plan) => {
                assert_eq!(plan.args, vec!["fix the flaky test"]);
                assert_eq!(plan.cwd.as_deref(), Some(Path::new("/Users/me/src/api")));
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[tokio::test]
    async fn start_without_a_prompt_opens_an_empty_session() {
        let a = CodexAdapter::with_binary("/usr/bin/true");
        let outcome = a
            .start(StartRequest {
                operation_id: "op".into(),
                cwd: "/tmp".into(),
                prompt: None,
            })
            .await
            .unwrap();
        match outcome {
            StartOutcome::Interactive(plan) => assert!(plan.args.is_empty()),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[tokio::test]
    async fn resume_reopens_the_conversation_in_its_directory() {
        let a = CodexAdapter::with_binary("/usr/bin/true");
        let key = SessionKey::new(Provider::Codex, "01a07697-25db-7b01-ad8b-1aa4ce86c953");

        let plan = a.resume(&key, Path::new("/Users/me/src/api")).await.unwrap();
        assert_eq!(plan.args, vec!["resume", "01a07697-25db-7b01-ad8b-1aa4ce86c953"]);
        assert_eq!(plan.cwd.as_deref(), Some(Path::new("/Users/me/src/api")));
    }

    /// The daemon starts lazily, so whether it runs is found per call, not
    /// once at startup: the operations are supported whenever Codex is.
    #[tokio::test]
    async fn observe_attach_and_stop_are_supported_with_or_without_a_daemon() {
        let home = tempfile::tempdir().unwrap();
        let caps = CodexAdapter::with_binary("/usr/bin/true")
            .with_home(home.path())
            .capabilities()
            .await;
        assert!(caps.discover.is_supported());
        assert!(caps.observe.is_supported());
        assert!(caps.attach.is_supported());
        assert!(caps.resume.is_supported());
        assert!(caps.stop.is_supported());
        // What stop means for Codex is said wherever capabilities are shown.
        assert_eq!(caps.stop, Support::supported_as(STOP_NOTE));
        assert!(STOP_NOTE.contains("interrupts the current turn"));
        assert!(caps.delete.is_supported());
        assert!(!caps.preview.is_supported());

        let none = CodexAdapter {
            binary: None,
            ..CodexAdapter::with_binary("/x")
        };
        assert!(!none.capabilities().await.observe.is_supported());
    }

    // ----- through a fake daemon -------------------------------------------

    use crate::providers::codex_app::fake::{self, FakeDaemon};
    use serde_json::{Value, json};
    use std::sync::Arc;

    const LIVE: &str = "019a0000-0000-7000-8000-000000000001";
    const WAITING: &str = "019a0000-0000-7000-8000-000000000002";
    const IDLE: &str = "019a0000-0000-7000-8000-000000000003";
    const HISTORY: &str = "019a0000-0000-7000-8000-000000000004";

    const QUICK: Limits = Limits {
        connect: Duration::from_millis(500),
        request: Duration::from_millis(500),
        total: Duration::from_millis(800),
    };

    /// A daemon holding LIVE (running turn "turn-7"), WAITING (on approval)
    /// and IDLE; HISTORY is not loaded. `interrupt` answers turn/interrupt.
    fn codex_daemon(home: &Path, interrupt: bool) -> FakeDaemon {
        fake::serve(
            home,
            home,
            Arc::new(move |req: &Value| {
                let id = req["id"].clone();
                let thread = req["params"]["threadId"].as_str().unwrap_or_default();
                let result = match req["method"].as_str().unwrap_or_default() {
                    "thread/loaded/list" => json!({"data": [LIVE, WAITING, IDLE], "nextCursor": null}),
                    "thread/read" => {
                        let status = match thread {
                            LIVE => json!({"type": "active", "activeFlags": []}),
                            WAITING => json!({"type": "active", "activeFlags": ["waitingOnApproval"]}),
                            IDLE => json!({"type": "idle"}),
                            _ => json!({"type": "notLoaded"}),
                        };
                        json!({"thread": {"id": thread, "status": status, "cwd": "/w/live", "turns": []}})
                    }
                    "thread/turns/list" => {
                        let status = if thread == LIVE { "inProgress" } else { "completed" };
                        json!({"data": [{"id": "turn-7", "status": status, "items": []}], "nextCursor": null})
                    }
                    "turn/interrupt" if interrupt => json!({}),
                    "turn/start" | "turn/steer" => {
                        json!({"turn": {"id": "turn-8", "status": "inProgress", "items": []}})
                    }
                    "turn/interrupt" => return vec![],
                    _ => return vec![json!({"id": id, "error": {"code": -32601, "message": "unknown"}})],
                };
                vec![json!({"id": id, "result": result})]
            }),
        )
    }

    fn adapter(home: &Path) -> CodexAdapter {
        CodexAdapter::with_binary("/usr/bin/true")
            .with_home(home)
            .with_limits(QUICK)
    }

    fn key(id: &str) -> SessionKey {
        SessionKey::new(Provider::Codex, id)
    }

    #[tokio::test]
    async fn observe_reports_each_loaded_thread_and_nothing_else() {
        let home = tempfile::tempdir().unwrap();
        let fake = codex_daemon(home.path(), true);
        let keys = [key(LIVE), key(WAITING), key(IDLE), key(HISTORY)];
        let updates = adapter(home.path()).observe(&keys).await.unwrap();
        let got: Vec<(&str, RuntimeState)> = updates
            .iter()
            .map(|u| (u.key.native_session_id.as_str(), u.runtime.state))
            .collect();
        assert_eq!(
            got,
            [
                (LIVE, RuntimeState::Running),
                (WAITING, RuntimeState::WaitingApproval),
                (IDLE, RuntimeState::Idle),
            ]
        );
        assert!(matches!(
            &updates[0].runtime.handle,
            Some(RuntimeHandle::CodexThread { thread_id, .. }) if thread_id == LIVE
        ));
        // The unloaded thread is not even read.
        let reads: Vec<String> = fake
            .received
            .lock()
            .unwrap()
            .iter()
            .filter(|v| v["method"] == "thread/read")
            .map(|v| v["params"]["threadId"].as_str().unwrap().to_string())
            .collect();
        assert!(!reads.contains(&HISTORY.to_string()));
    }

    #[tokio::test]
    async fn no_daemon_observes_nothing_and_rows_stay_unknown() {
        let home = home_with(
            &[("rollout-x.jsonl", meta_line(LIVE, "/w", &days_ago(1), "\"cli\""))],
            None,
        );
        let a = adapter(home.path());
        assert!(a.observe(&[key(LIVE)]).await.unwrap().is_empty());
        let d = a.discover().await.unwrap();
        assert_eq!(d.sessions[0].runtime.state, RuntimeState::Unknown);
        assert!(d.scope_note.contains("no Codex daemon"), "{}", d.scope_note);
    }

    #[tokio::test]
    async fn a_daemon_for_another_codex_home_is_not_believed() {
        let home = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let _fake = fake::serve(
            home.path(),
            other.path(),
            Arc::new(|req: &Value| {
                vec![json!({"id": req["id"], "result": {"data": [LIVE], "nextCursor": null}})]
            }),
        );
        let a = adapter(home.path());
        assert!(a.observe(&[key(LIVE)]).await.unwrap().is_empty());
        assert!(a.attach(&key(LIVE)).await.unwrap_err().is_unsupported());
    }

    #[tokio::test]
    async fn discovery_overlays_the_daemon_on_history() {
        let home = home_with(
            &[
                (
                    "rollout-a.jsonl",
                    meta_line(LIVE, "/w/live", &days_ago(1), "\"cli\""),
                ),
                (
                    "rollout-b.jsonl",
                    meta_line(HISTORY, "/w/old", &days_ago(2), "\"cli\""),
                ),
            ],
            None,
        );
        let _fake = codex_daemon(home.path(), true);
        let d = adapter(home.path()).discover().await.unwrap();
        let state = |id: &str| {
            d.sessions
                .iter()
                .find(|s| s.key.native_session_id == id)
                .unwrap()
                .runtime
                .state
        };
        assert_eq!(state(LIVE), RuntimeState::Running);
        assert_eq!(state(HISTORY), RuntimeState::Unknown);
        assert!(
            d.scope_note.contains("1 running in the Codex daemon"),
            "{}",
            d.scope_note
        );
    }

    #[tokio::test]
    async fn an_old_daemon_without_the_method_leaves_discovery_working() {
        let home = home_with(
            &[("rollout-a.jsonl", meta_line(LIVE, "/w", &days_ago(1), "\"cli\""))],
            None,
        );
        let _fake = fake::serve(
            home.path(),
            home.path(),
            Arc::new(|req: &Value| {
                vec![json!({"id": req["id"], "error": {"code": -32601, "message": "no"}})]
            }),
        );
        let a = adapter(home.path());
        assert!(a.observe(&[key(LIVE)]).await.unwrap_err().is_unsupported());
        let d = a.discover().await.unwrap();
        assert_eq!(d.sessions.len(), 1);
        assert_eq!(d.sessions[0].runtime.state, RuntimeState::Unknown);
        assert!(d.scope_note.contains("unconfirmed"), "{}", d.scope_note);
    }

    #[tokio::test]
    async fn attach_rejoins_a_thread_the_daemon_holds() {
        let home = tempfile::tempdir().unwrap();
        let _fake = codex_daemon(home.path(), true);
        let plan = adapter(home.path()).attach(&key(LIVE)).await.unwrap();
        assert_eq!(plan.args, vec!["resume", LIVE]);
        assert_eq!(plan.cwd.as_deref(), Some(Path::new("/w/live")));
    }

    /// Resuming a thread the daemon does not hold could run it twice, next
    /// to a `--no-daemon` terminal. Attach refuses instead.
    #[tokio::test]
    async fn attach_refuses_a_thread_the_daemon_does_not_hold() {
        let home = tempfile::tempdir().unwrap();
        let a = adapter(home.path());
        // No daemon at all.
        let err = a.attach(&key(LIVE)).await.unwrap_err();
        assert!(err.is_unsupported(), "{err}");
        assert!(
            err.to_string().contains("not running in the Codex daemon"),
            "{err}"
        );
        // A daemon that has not loaded it.
        let _fake = codex_daemon(home.path(), true);
        let err = a.attach(&key(HISTORY)).await.unwrap_err();
        assert!(err.is_unsupported(), "{err}");
    }

    #[tokio::test]
    async fn stop_interrupts_the_running_turn_and_leaves_the_session_open() {
        let home = tempfile::tempdir().unwrap();
        let fake = codex_daemon(home.path(), true);
        let result = adapter(home.path()).stop(&key(LIVE)).await.unwrap();
        assert!(
            matches!(&result, StopResult::Interrupted { note } if note.contains("turn-7") && note.contains("stays open")),
            "{result:?}"
        );
        let sent = fake.received.lock().unwrap().clone();
        let interrupt = sent.iter().find(|v| v["method"] == "turn/interrupt").unwrap();
        assert_eq!(interrupt["params"], json!({"threadId": LIVE, "turnId": "turn-7"}));
    }

    #[tokio::test]
    async fn stop_with_no_turn_running_interrupts_nothing() {
        let home = tempfile::tempdir().unwrap();
        let fake = codex_daemon(home.path(), true);
        let result = adapter(home.path()).stop(&key(IDLE)).await.unwrap();
        assert!(matches!(&result, StopResult::NothingRunning { .. }), "{result:?}");
        assert!(!fake.methods().contains(&"turn/interrupt".to_string()));
    }

    #[tokio::test]
    async fn stop_unconfirmed_in_time_is_requested_not_failed() {
        let home = tempfile::tempdir().unwrap();
        let _fake = codex_daemon(home.path(), false);
        let result = adapter(home.path()).stop(&key(LIVE)).await.unwrap();
        assert!(matches!(result, StopResult::Requested { .. }), "{result:?}");
    }

    #[tokio::test]
    async fn stop_refuses_without_the_thread_in_the_daemon() {
        let home = tempfile::tempdir().unwrap();
        let a = adapter(home.path());
        assert!(a.stop(&key(LIVE)).await.unwrap_err().is_unsupported());
        let fake = codex_daemon(home.path(), true);
        assert!(a.stop(&key(HISTORY)).await.unwrap_err().is_unsupported());
        assert!(!fake.methods().contains(&"turn/interrupt".to_string()));
    }

    fn reply(text: &str) -> ReplyRequest {
        ReplyRequest {
            text: text.into(),
            cwd: "/w".into(),
            confirmed: false,
        }
    }

    fn sent(fake: &FakeDaemon, method: &str) -> Option<Value> {
        let all = fake.received.lock().unwrap().clone();
        all.into_iter()
            .find(|v| v["method"] == method)
            .map(|v| v["params"].clone())
    }

    #[tokio::test]
    async fn reply_starts_a_turn_on_an_idle_thread() {
        let home = tempfile::tempdir().unwrap();
        let fake = codex_daemon(home.path(), true);
        let out = adapter(home.path())
            .reply(&key(IDLE), reply(" run the tests "))
            .await
            .unwrap();
        assert!(matches!(out, ReplyOutcome::Sent { .. }), "{out:?}");
        assert_eq!(
            sent(&fake, "turn/start").unwrap(),
            json!({"threadId": IDLE, "input": [{"type": "text", "text": "run the tests", "text_elements": []}]})
        );
        assert!(sent(&fake, "turn/steer").is_none());
    }

    #[tokio::test]
    async fn reply_steers_the_turn_in_progress() {
        let home = tempfile::tempdir().unwrap();
        let fake = codex_daemon(home.path(), true);
        let out = adapter(home.path())
            .reply(&key(LIVE), reply("also lint"))
            .await
            .unwrap();
        assert!(
            matches!(&out, ReplyOutcome::Sent { note } if note.contains("turn-7")),
            "{out:?}"
        );
        let steer = sent(&fake, "turn/steer").unwrap();
        assert_eq!(steer["expectedTurnId"], "turn-7");
        assert_eq!(steer["input"][0]["text"], "also lint");
        assert!(sent(&fake, "turn/start").is_none());
    }

    #[tokio::test]
    async fn reply_refuses_a_waiting_or_unheld_thread_and_sends_nothing() {
        let home = tempfile::tempdir().unwrap();
        let a = adapter(home.path());
        let err = a.reply(&key(IDLE), reply("hi")).await.unwrap_err();
        assert!(
            err.to_string().contains("not running in the Codex daemon"),
            "{err}"
        );
        let fake = codex_daemon(home.path(), true);
        let err = a.reply(&key(WAITING), reply("hi")).await.unwrap_err();
        assert!(err.to_string().contains("answer its request first"), "{err}");
        let err = a.reply(&key(HISTORY), reply("hi")).await.unwrap_err();
        assert!(err.is_unsupported(), "{err}");
        assert!(sent(&fake, "turn/start").is_none() && sent(&fake, "turn/steer").is_none());
    }

    /// A daemon that accepts but never answers costs attach at most the
    /// connection's one deadline, and attach then refuses.
    #[tokio::test]
    async fn a_stalled_daemon_cannot_hold_attach_past_the_deadline() {
        let home = tempfile::tempdir().unwrap();
        let _fake = fake::serve(home.path(), home.path(), Arc::new(|_: &Value| vec![]));
        let started = std::time::Instant::now();
        let err = adapter(home.path()).attach(&key(LIVE)).await.unwrap_err();
        assert!(matches!(err, AdapterError::Timeout { .. }), "{err}");
        assert!(started.elapsed() < QUICK.total + Duration::from_millis(300));
    }

    #[test]
    fn the_timer_polls_codex_by_observing() {
        assert!(CodexAdapter::with_binary("/x").polls_by_observe());
    }

    #[tokio::test]
    async fn delete_passes_the_uuid_and_skips_the_prompt() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("args");
        let fake = dir.path().join("codex");
        std::fs::write(&fake, format!("#!/bin/sh\necho \"$@\" > {}\n", log.display())).unwrap();
        let mut perms = std::fs::metadata(&fake).unwrap().permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
        std::fs::set_permissions(&fake, perms).unwrap();

        let a = CodexAdapter::with_binary(&fake);
        assert!(a.capabilities().await.delete.is_supported());
        let id = "01a07697-25db-7b01-ad8b-1aa4ce86c953";
        a.delete(&SessionKey::new(Provider::Codex, id)).await.unwrap();
        assert_eq!(
            std::fs::read_to_string(&log).unwrap().trim(),
            format!("delete --force {id}")
        );
    }

    #[tokio::test]
    async fn discovery_reads_the_configured_home() {
        let home = home_with(
            &[(
                "rollout-x.jsonl",
                meta_line(
                    "55555555-5555-5555-5555-555555555555",
                    "/w",
                    &days_ago(1),
                    "\"cli\"",
                ),
            )],
            None,
        );
        let a = CodexAdapter::with_binary("/usr/bin/true").with_home(home.path());
        let d = a.discover().await.unwrap();
        assert_eq!(d.sessions.len(), 1);
        assert!(d.scope_note.contains("Codex daemon"), "{}", d.scope_note);
    }
}
