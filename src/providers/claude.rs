//! Claude Code adapter, built on the official CLI.
//!
//! `claude agents --json` prints active sessions as a JSON array and does not
//! need a TTY; `--all` adds completed background sessions. Both are called, and
//! the difference between them is what tells a finished-but-alive session
//! (Idle) from one whose process is gone (Stopped) — `state: "done"` alone does
//! not say which, and it never means the user's work is done.
//!
//! Operations use the documented subcommands: `claude attach <id>`,
//! `claude stop <id>`, `claude logs <id>`, `claude --resume <sessionId>`, and
//! `claude --bg` to start. The short `id` is the operation handle; the
//! `sessionId` UUID is the identity.

use std::path::{Path, PathBuf};
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, TimeZone, Utc};
use serde::Deserialize;

use super::process::{find_in_path, run, version_of};
use super::{
    Adapter, AdapterError, AttachPlan, Discovery, ReplyOutcome, ReplyRequest, RuntimeUpdate, StartOutcome,
    StartRequest, StartResult, StopResult,
};
use crate::model::{
    Capabilities, Operation, Origin, Provider, Runtime, RuntimeHandle, RuntimeState, Session, SessionKey,
    Support, text,
};
use crate::transcript::{self, Turn};

pub const BINARY: &str = "claude";

/// Why `preview` is unsupported.
///
/// `claude logs <id>` prints the session's recent *terminal screen*, not its
/// conversation: after the escape sequences are stripped, its tail is the
/// status bar and spinner, so it cannot serve as an excerpt. The transcript
/// does hold the conversation, but agnt reads it only for the conversation
/// pane (`conversation`); no row excerpt is taken from it.
pub const PREVIEW_REASON: &str =
    "no row excerpt is taken; the transcript is read for the conversation pane only";

/// Tools whose permission prompt is also a question: allowing one needs the
/// user's reply (`updatedInput`) along with it, which a `PermissionRequest`
/// hook answering from the agnt list cannot give. Their prompts stay in the
/// session.
pub const ASKED_IN_SESSION: [&str; 2] = ["AskUserQuestion", "ExitPlanMode"];
const LIST_TIMEOUT: Duration = Duration::from_secs(15);
const STOP_TIMEOUT: Duration = Duration::from_secs(30);
const DELETE_TIMEOUT: Duration = Duration::from_secs(30);
const START_TIMEOUT: Duration = Duration::from_secs(120);

/// One element of `claude agents --json`. Unknown fields are ignored so a
/// newer CLI does not break the list.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentEntry {
    /// Short handle taken by `attach`, `logs`, `stop`, and `rm`. Only
    /// background jobs have one: an interactive session running in its own
    /// terminal is listed (as `kind: "interactive"`) without it.
    #[serde(default)]
    pub id: Option<String>,
    /// Conversation UUID. Absent on older versions, where `id` is the identity.
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub cwd: Option<PathBuf>,
    #[serde(default)]
    pub kind: Option<String>,
    /// Epoch milliseconds.
    #[serde(default)]
    pub started_at: Option<i64>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub state: Option<String>,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub pid: Option<u32>,
}

impl AgentEntry {
    /// The conversation's permanent identity. Empty only for an entry with
    /// neither field, which `parse_entries` drops.
    pub fn native_id(&self) -> &str {
        self.session_id.as_deref().or(self.id.as_deref()).unwrap_or("")
    }

    fn started(&self) -> Option<DateTime<Utc>> {
        self.started_at
            .and_then(|ms| Utc.timestamp_millis_opt(ms).single())
    }

    /// Map the provider's `state` onto a RuntimeState.
    ///
    /// `live` says the entry came from the default listing, which is the only
    /// evidence that the execution is still around. `blocked` becomes
    /// WaitingInput because the JSON does not separate an approval request
    /// from a question; both sort and group together, so the distinction does
    /// not change the list.
    ///
    /// An interactive session has no `state`, only the process `status`:
    /// `busy` is a turn in progress and `idle` a finished one. Anything else
    /// stays Unknown rather than being guessed.
    pub fn runtime_state(&self, live: bool) -> RuntimeState {
        match (self.state.as_deref(), self.status.as_deref()) {
            (Some("working"), _) => RuntimeState::Running,
            (Some("blocked"), _) => RuntimeState::WaitingInput,
            (Some("done"), _) if live => RuntimeState::Idle,
            (Some("done"), _) => RuntimeState::Stopped,
            (Some("error") | Some("failed"), _) => RuntimeState::Error,
            (None, Some("busy")) if live => RuntimeState::Running,
            (None, Some("idle")) if live => RuntimeState::Idle,
            _ => RuntimeState::Unknown,
        }
    }

    fn evidence(&self, live: bool) -> String {
        format!(
            "claude agents --json: state={}, status={}, {}",
            self.state.as_deref().unwrap_or("-"),
            self.status.as_deref().unwrap_or("-"),
            if live {
                "listed as active"
            } else {
                "completed only"
            },
        )
    }

    pub fn to_session(&self, live: bool) -> Session {
        let key = SessionKey::new(Provider::Claude, self.native_id());
        let cwd = self.cwd.clone().unwrap_or_else(|| PathBuf::from("."));
        let mut s = Session::new(key, cwd);
        s.title = self
            .name
            .as_ref()
            .map(|n| text::sanitize(n))
            .filter(|n| !n.is_empty());
        s.origin = Origin::Discovered;
        s.last_activity_at = self.started();
        s.runtime = Runtime {
            state: self.runtime_state(live),
            handle: self.id.clone().map(|job_id| RuntimeHandle::ClaudeJob { job_id }),
            evidence: self.evidence(live),
            observed_at: Some(Utc::now()),
            last_known_state: None,
        };
        if s.runtime.state != RuntimeState::Unknown {
            s.runtime.last_known_state = Some(s.runtime.state);
        }
        s
    }
}

/// How long a reply waits for a stopped session to leave the active
/// listing before continuing it, which would otherwise start a copy.
const STOP_SETTLE: Duration = Duration::from_secs(5);

#[derive(Debug, Clone)]
pub struct ClaudeAdapter {
    binary: Option<PathBuf>,
    /// See `STOP_SETTLE`; shorter in tests.
    settle: Duration,
}

impl ClaudeAdapter {
    pub fn detect() -> Self {
        Self {
            binary: find_in_path(BINARY),
            settle: STOP_SETTLE,
        }
    }

    pub fn with_binary(path: impl Into<PathBuf>) -> Self {
        Self {
            binary: Some(path.into()),
            settle: STOP_SETTLE,
        }
    }

    /// Wait until the active listing no longer shows `session_id`.
    async fn wait_until_inactive(&self, session_id: &str) -> Result<(), AdapterError> {
        let deadline = tokio::time::Instant::now() + self.settle;
        loop {
            if !self
                .list(false)
                .await?
                .iter()
                .any(|e| e.native_id() == session_id)
            {
                return Ok(());
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(AdapterError::Timeout {
                    command: "claude stop (still listed as active; nothing was sent)".into(),
                    timeout_ms: self.settle.as_millis() as u64,
                });
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    fn bin(&self, operation: Operation) -> Result<&Path, AdapterError> {
        self.binary.as_deref().ok_or(AdapterError::Unsupported {
            provider: Provider::Claude,
            operation,
            reason: format!("`{BINARY}` not found in PATH"),
        })
    }

    async fn list(&self, all: bool) -> Result<Vec<AgentEntry>, AdapterError> {
        let bin = self.bin(Operation::Discover)?;
        let args: &[&str] = if all {
            &["agents", "--json", "--all"]
        } else {
            &["agents", "--json"]
        };
        let out = run(bin, args, None, LIST_TIMEOUT).await?;
        parse_entries(&out.stdout)
    }

    /// The short handle `attach`, `logs`, and `stop` take. Looked up rather
    /// than derived from the UUID, so a change in how Claude shortens IDs
    /// cannot send an operation to the wrong session.
    async fn job_id_for(&self, key: &SessionKey, operation: Operation) -> Result<String, AdapterError> {
        job_id_of(self.entry_for(key, operation).await?, operation)
    }

    async fn entry_for(&self, key: &SessionKey, operation: Operation) -> Result<AgentEntry, AdapterError> {
        let entries = self.list(true).await?;
        entries
            .into_iter()
            .find(|e| e.native_id() == key.native_session_id)
            .ok_or(AdapterError::Unsupported {
                provider: Provider::Claude,
                operation,
                reason: format!(
                    "`claude agents --json --all` does not list {}; it may have been removed",
                    key.native_session_id
                ),
            })
    }
}

/// Why an operation that needs a background job's handle is refused for an
/// interactive session. Resuming it instead would run the conversation twice.
pub const INTERACTIVE_REASON: &str =
    "this session runs interactively in its own terminal, not as a background job; switch to that terminal";

/// Why resume is refused for a session running interactively elsewhere.
pub const RESUME_INTERACTIVE_REASON: &str =
    "this session is running interactively in another terminal; resuming it here would run it twice";

/// Why a reply is refused for a session that is open in its own terminal.
pub const REPLY_INTERACTIVE_REASON: &str =
    "this session is open interactively in another terminal; reply there";

/// Why a reply is refused while a background job works or waits. Claude
/// takes a message mid-turn only in the session itself.
pub const REPLY_BUSY_REASON: &str =
    "it is working or waiting on you; attach (Enter on an empty prompt) to reply in the session";

/// What a reply to an idle background job does, asked before it is done.
pub const REPLY_IDLE_QUESTION: &str = "This session is idle but still open in Claude's background service, \
which takes no message from outside it. Replying stops it, then continues it in the background with your message, \
under the same ID. Commands it left running in the background stop with it.";

/// Why a reply that would start with `-` is refused: `claude` would read it
/// as an option.
pub const REPLY_DASH_REASON: &str =
    "a reply starting with '-' would be read as an option by `claude`; start it with something else";

/// What Claude does with a reply, as `agnt doctor` says it.
pub const REPLY_NOTE: &str =
    "continues a stopped or idle session in the background; refused while it works or waits";

/// True when the active listing shows `session_id` as an interactive
/// session, one with no background job handle.
fn running_interactively(active: &[AgentEntry], session_id: &str) -> bool {
    active
        .iter()
        .any(|e| e.id.is_none() && e.native_id() == session_id)
}

/// The job handle an operation needs, or why there is none.
fn job_id_of(entry: AgentEntry, operation: Operation) -> Result<String, AdapterError> {
    entry.id.ok_or(AdapterError::Unsupported {
        provider: Provider::Claude,
        operation,
        reason: INTERACTIVE_REASON.into(),
    })
}

/// Parse `claude agents --json`. An empty body is an empty list, not an error.
/// An entry with neither a job handle nor a session ID names nothing agnt can
/// show, so it is dropped rather than failing the whole listing.
pub fn parse_entries(stdout: &[u8]) -> Result<Vec<AgentEntry>, AdapterError> {
    let text = String::from_utf8_lossy(stdout);
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    let entries: Vec<AgentEntry> = serde_json::from_str(trimmed).map_err(|e| AdapterError::CliFailed {
        command: "claude agents --json".into(),
        status: "unparsable output".into(),
        stderr: e.to_string(),
    })?;
    Ok(entries
        .into_iter()
        .filter(|e| !e.native_id().is_empty())
        .collect())
}

/// Merge the active listing and the full listing into one set of sessions.
/// An entry present in `active` is live; the rest are completed.
pub fn merge_listings(active: &[AgentEntry], all: &[AgentEntry]) -> Vec<Session> {
    let live: Vec<&str> = active.iter().map(AgentEntry::native_id).collect();
    let mut sessions: Vec<Session> = Vec::new();
    // `all` should be a superset, but a session that raced into completion
    // between the two calls would only be in `active`; keep both sides.
    for entry in all.iter().chain(active.iter()) {
        let id = entry.native_id();
        if sessions.iter().any(|s| s.key.native_session_id == id) {
            continue;
        }
        sessions.push(entry.to_session(live.contains(&id)));
    }
    sessions
}

#[async_trait]
impl Adapter for ClaudeAdapter {
    fn provider(&self) -> Provider {
        Provider::Claude
    }

    fn binary(&self) -> Option<&Path> {
        self.binary.as_deref()
    }

    async fn version(&self) -> Result<String, AdapterError> {
        version_of(self.binary.as_deref(), BINARY).await
    }

    async fn capabilities(&self) -> Capabilities {
        match &self.binary {
            None => Capabilities::none(format!("`{BINARY}` not found in PATH")),
            Some(_) => Capabilities {
                discover: Support::Supported,
                observe: Support::Supported,
                preview: Support::unsupported(PREVIEW_REASON),
                start: Support::Supported,
                attach: Support::Supported,
                resume: Support::Supported,
                reply: Support::supported_as(REPLY_NOTE),
                stop: Support::Supported,
                delete: Support::Supported,
            },
        }
    }

    async fn discover(&self) -> Result<Discovery, AdapterError> {
        let (active, all) = tokio::try_join!(self.list(false), self.list(true))?;
        let note = format!(
            "claude agents --json: {} active, {} including completed",
            active.len(),
            all.len()
        );
        Ok(Discovery {
            sessions: merge_listings(&active, &all),
            scope_note: note,
            complete: true,
        })
    }

    async fn observe(&self, keys: &[SessionKey]) -> Result<Vec<RuntimeUpdate>, AdapterError> {
        let discovery = self.discover().await?;
        Ok(discovery
            .sessions
            .into_iter()
            .filter(|s| keys.contains(&s.key))
            .map(|s| RuntimeUpdate {
                key: s.key,
                runtime: s.runtime,
            })
            .collect())
    }

    async fn preview(&self, _key: &SessionKey, _max_chars: usize) -> Result<Option<String>, AdapterError> {
        Err(AdapterError::Unsupported {
            provider: Provider::Claude,
            operation: Operation::Preview,
            reason: PREVIEW_REASON.to_string(),
        })
    }

    async fn conversation(&self, key: &SessionKey, max_turns: usize) -> Result<Vec<Turn>, AdapterError> {
        let Some(home) = transcript::default_claude_home() else {
            return Ok(Vec::new());
        };
        let id = key.native_session_id.clone();
        let read = tokio::task::spawn_blocking(move || match transcript::find_claude(&home, &id) {
            Some(path) => transcript::read_tail(&path, transcript::parse_claude, max_turns),
            None => Ok(Vec::new()),
        });
        Ok(read.await.map_err(std::io::Error::other)??)
    }

    async fn start(&self, req: StartRequest) -> Result<StartOutcome, AdapterError> {
        let bin = self.bin(Operation::Start)?;
        let prompt = req.prompt.as_deref().unwrap_or("").trim();
        if prompt.is_empty() {
            return Err(AdapterError::Unsupported {
                provider: Provider::Claude,
                operation: Operation::Start,
                reason: "a background Claude session needs an initial prompt".into(),
            });
        }
        let out = run(bin, &["--bg", prompt], Some(&req.cwd), START_TIMEOUT).await?;
        let printed = String::from_utf8_lossy(&out.stdout);
        let job_id = printed
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .ok_or_else(|| AdapterError::CliFailed {
                command: "claude --bg".into(),
                status: "no id printed".into(),
                stderr: String::from_utf8_lossy(&out.stderr).trim().to_string(),
            })?
            .to_string();

        // `--bg` prints the short id; look the conversation UUID up so the row
        // gets its permanent key instead of the handle.
        let native = self
            .list(true)
            .await
            .ok()
            .and_then(|es| {
                es.into_iter()
                    .find(|e| e.id.as_deref() == Some(job_id.as_str()))
                    .map(|e| e.native_id().to_string())
            })
            .unwrap_or_else(|| job_id.clone());

        Ok(StartOutcome::Started(StartResult {
            key: SessionKey::new(Provider::Claude, native),
            handle: Some(RuntimeHandle::ClaudeJob { job_id }),
        }))
    }

    async fn attach(&self, key: &SessionKey) -> Result<AttachPlan, AdapterError> {
        let bin = self.bin(Operation::Attach)?;
        let job_id = self.job_id_for(key, Operation::Attach).await?;
        Ok(AttachPlan {
            program: bin.to_path_buf(),
            args: vec!["attach".into(), job_id],
            cwd: None,
            note: ATTACH_NOTE.into(),
        })
    }

    async fn resume(&self, key: &SessionKey, cwd: &Path) -> Result<AttachPlan, AdapterError> {
        let bin = self.bin(Operation::Resume)?;
        // An interactive session still running in its own terminal would run
        // twice. A listing that fails says nothing either way, so resume is
        // allowed then, as it was before interactive sessions were listed.
        if let Ok(active) = self.list(false).await
            && running_interactively(&active, &key.native_session_id)
        {
            return Err(AdapterError::Unsupported {
                provider: Provider::Claude,
                operation: Operation::Resume,
                reason: RESUME_INTERACTIVE_REASON.into(),
            });
        }
        Ok(AttachPlan {
            program: bin.to_path_buf(),
            args: vec!["--resume".into(), key.native_session_id.clone()],
            cwd: Some(cwd.to_path_buf()),
            note: "Reopening the saved conversation. This does not reattach to a run that was already going."
                .into(),
        })
    }

    /// `claude --bg --resume <id> <text>` continues the conversation in the
    /// background under the same ID, but only once nothing has it open:
    /// with the session still active it starts a copy instead. So a stopped
    /// session is continued at once, an idle background job is stopped
    /// first once the user agrees, and anything working, waiting, or open
    /// in a terminal is refused.
    async fn reply(&self, key: &SessionKey, req: ReplyRequest) -> Result<ReplyOutcome, AdapterError> {
        let bin = self.bin(Operation::Reply)?;
        let refuse = |reason: &str| AdapterError::Unsupported {
            provider: Provider::Claude,
            operation: Operation::Reply,
            reason: reason.into(),
        };
        let text = req.text.trim();
        if text.starts_with('-') {
            return Err(refuse(REPLY_DASH_REASON));
        }
        let id = key.native_session_id.as_str();
        let active = self.list(false).await?;
        if let Some(entry) = active.iter().find(|e| e.native_id() == id) {
            let Some(job) = entry.id.clone() else {
                return Err(refuse(REPLY_INTERACTIVE_REASON));
            };
            if entry.runtime_state(true) != RuntimeState::Idle {
                return Err(refuse(REPLY_BUSY_REASON));
            }
            if !req.confirmed {
                return Ok(ReplyOutcome::Confirm {
                    question: REPLY_IDLE_QUESTION.into(),
                });
            }
            run(bin, &["stop", &job], None, STOP_TIMEOUT).await?;
            self.wait_until_inactive(id).await?;
        }
        let out = run(
            bin,
            &["--bg", "--resume", id, text],
            Some(&req.cwd),
            START_TIMEOUT,
        )
        .await?;
        let printed = String::from_utf8_lossy(&out.stdout);
        let handle = printed
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .unwrap_or("");
        // Claude starts a copy when it thinks the session is still running.
        // The copy has another ID, so this one missing from the listing
        // says the reply went there.
        let continued = self
            .list(false)
            .await
            .map(|es| es.iter().any(|e| e.native_id() == id))
            .unwrap_or(true);
        let note = if continued {
            "sent; Claude continues the session in the background".to_string()
        } else {
            format!(
                "Claude took the reply as `{handle}` but does not list it under this session; it may have started a copy"
            )
        };
        Ok(ReplyOutcome::Sent { note })
    }

    async fn stop(&self, key: &SessionKey) -> Result<StopResult, AdapterError> {
        let bin = self.bin(Operation::Stop)?;
        let job_id = self.job_id_for(key, Operation::Stop).await?;
        run(bin, &["stop", &job_id], None, STOP_TIMEOUT).await?;
        Ok(StopResult::Confirmed)
    }

    /// A session still in the active listing is stopped first, so delete is
    /// one gesture whatever the state. `claude rm` also removes the session's
    /// worktree, and refuses when that would lose unpushed commits. agnt never
    /// passes the flags that override the refusal; Claude's message is shown.
    async fn delete(&self, key: &SessionKey) -> Result<(), AdapterError> {
        let bin = self.bin(Operation::Delete)?;
        let job_id = job_id_of(self.entry_for(key, Operation::Delete).await?, Operation::Delete)?;
        if self
            .list(false)
            .await?
            .iter()
            .any(|e| e.id.as_deref() == Some(job_id.as_str()))
        {
            run(bin, &["stop", &job_id], None, STOP_TIMEOUT).await?;
        }
        run(bin, &["rm", &job_id], None, DELETE_TIMEOUT).await?;
        Ok(())
    }
}

/// `claude attach` runs inside Claude's agent view, so leaving the session
/// (Left arrow, `/exit`) lands there, not in agnt. Ctrl+Z detaches and ends
/// the client, which hands the terminal back.
const ATTACH_NOTE: &str = "Claude owns the terminal now. Press Ctrl+Z to come back to agnt. \
Leaving the session another way opens Claude's agent view; quit it to return. \
The session keeps running either way.";

#[cfg(test)]
mod tests {
    use super::*;

    /// Captured from `claude agents --json` on 2026-09-16, CLI 2.1.270.
    const SAMPLE: &str = r#"[
      {"id":"5175105c","cwd":"/Users/me/src/reed","kind":"background","startedAt":1786708446815,
       "sessionId":"5175105c-ec25-4624-a2f9-9addbe8d6ec3","name":"auth subscription","state":"blocked"},
      {"pid":3676,"id":"3f6a6553","cwd":"/Users/me/src/agnt","kind":"background","startedAt":1789285723075,
       "sessionId":"3f6a6553-7021-4f78-b4fc-5803a9340fe9","name":"rust scaffolding","status":"busy","state":"working"},
      {"pid":30982,"id":"450b4952","cwd":"/Users/me/src/memo","kind":"background","startedAt":1789561225410,
       "sessionId":"450b4952-286f-4761-a89b-33d40a4fad2e","name":"clock in","status":"idle","state":"done"}
    ]"#;

    const COMPLETED: &str = r#"[
      {"id":"98f57e7a","cwd":"/Users/me/src/reed","kind":"background","startedAt":1786106639560,
       "sessionId":"98f57e7a-80ed-4212-b681-88cd88424c6c","name":"admin views","state":"done"}
    ]"#;

    fn entries(s: &str) -> Vec<AgentEntry> {
        parse_entries(s.as_bytes()).unwrap()
    }

    #[test]
    fn parses_the_real_json_shape() {
        let es = entries(SAMPLE);
        assert_eq!(es.len(), 3);
        assert_eq!(es[0].id.as_deref(), Some("5175105c"));
        assert_eq!(es[0].native_id(), "5175105c-ec25-4624-a2f9-9addbe8d6ec3");
        assert_eq!(es[1].pid, Some(3676));
        assert_eq!(es[2].name.as_deref(), Some("clock in"));
    }

    /// Captured from `claude agents --json` on 2026-12-13, CLI 2.1.337: an
    /// interactive session is listed without `id` or `state`.
    const WITH_INTERACTIVE: &str = r#"[
      {"pid":5120,"cwd":"/Users/me/src/agnt","kind":"interactive","startedAt":1789561225410,
       "sessionId":"7c0e5c1a-1111-4222-8333-944455556666","name":"triage","status":"busy"},
      {"pid":3676,"id":"3f6a6553","cwd":"/Users/me/src/agnt","kind":"background","startedAt":1789285723075,
       "sessionId":"3f6a6553-7021-4f78-b4fc-5803a9340fe9","name":"rust scaffolding","status":"busy","state":"working"},
      {"pid":1,"kind":"interactive","status":"busy"}
    ]"#;

    #[test]
    fn an_interactive_session_does_not_break_the_listing() {
        let es = entries(WITH_INTERACTIVE);
        // The entry with no identity at all is dropped; the rest are kept.
        assert_eq!(es.len(), 2);
        assert_eq!(es[0].id, None);
        assert_eq!(es[0].native_id(), "7c0e5c1a-1111-4222-8333-944455556666");
        let sessions = merge_listings(&es, &es);
        let interactive = sessions
            .iter()
            .find(|s| s.key.native_session_id.starts_with("7c0e5c1a"))
            .unwrap();
        assert_eq!(interactive.runtime.state, RuntimeState::Running);
        assert_eq!(interactive.runtime.handle, None);
        let job = sessions
            .iter()
            .find(|s| s.key.native_session_id.starts_with("3f6a6553"))
            .unwrap();
        assert!(job.runtime.handle.is_some());
    }

    #[test]
    fn an_interactive_status_maps_only_while_listed_active() {
        let mut e = entries(WITH_INTERACTIVE).remove(0);
        assert_eq!(e.runtime_state(true), RuntimeState::Running);
        e.status = Some("idle".into());
        assert_eq!(e.runtime_state(true), RuntimeState::Idle);
        assert_eq!(e.runtime_state(false), RuntimeState::Unknown);
        e.status = Some("something-new".into());
        assert_eq!(e.runtime_state(true), RuntimeState::Unknown);
    }

    #[test]
    fn resume_is_refused_only_for_a_session_running_interactively() {
        let active = entries(WITH_INTERACTIVE);
        assert!(running_interactively(
            &active,
            "7c0e5c1a-1111-4222-8333-944455556666"
        ));
        // A background job is attached, not guarded here; an absent one is free.
        assert!(!running_interactively(
            &active,
            "3f6a6553-7021-4f78-b4fc-5803a9340fe9"
        ));
        assert!(!running_interactively(&active, "not-listed"));
    }

    #[test]
    fn an_interactive_session_has_no_job_handle_to_operate_on() {
        let e = entries(WITH_INTERACTIVE).remove(0);
        for op in [Operation::Attach, Operation::Stop, Operation::Delete] {
            let err = job_id_of(e.clone(), op).unwrap_err();
            assert!(err.is_unsupported());
            assert!(err.to_string().contains("interactively"), "{err}");
        }
    }

    #[test]
    fn empty_output_is_an_empty_list() {
        assert!(parse_entries(b"").unwrap().is_empty());
        assert!(parse_entries(b"  \n").unwrap().is_empty());
        assert!(parse_entries(b"[]").unwrap().is_empty());
    }

    #[test]
    fn unknown_fields_and_states_do_not_break_parsing() {
        let json = r#"[{"id":"x1","sessionId":"x1-uuid","state":"hibernating","brandNewField":{"a":1}}]"#;
        let es = entries(json);
        assert_eq!(es[0].runtime_state(true), RuntimeState::Unknown);
    }

    #[test]
    fn done_is_idle_while_listed_active_and_stopped_once_completed() {
        let active = entries(SAMPLE);
        let all = entries(COMPLETED);
        let sessions = merge_listings(&active, &all);
        let by_id = |uuid: &str| {
            sessions
                .iter()
                .find(|s| s.key.native_session_id == uuid)
                .unwrap()
                .clone()
        };
        // Listed as active, turn finished -> Idle, never WorkflowState::Done.
        assert_eq!(
            by_id("450b4952-286f-4761-a89b-33d40a4fad2e").runtime.state,
            RuntimeState::Idle
        );
        // Only in the --all listing -> the process is gone.
        assert_eq!(
            by_id("98f57e7a-80ed-4212-b681-88cd88424c6c").runtime.state,
            RuntimeState::Stopped
        );
        assert_eq!(
            by_id("3f6a6553-7021-4f78-b4fc-5803a9340fe9").runtime.state,
            RuntimeState::Running
        );
        // `blocked` does not say approval or input; it groups with both.
        assert_eq!(
            by_id("5175105c-ec25-4624-a2f9-9addbe8d6ec3").runtime.state,
            RuntimeState::WaitingInput
        );
    }

    #[test]
    fn merge_lists_each_session_once_and_keeps_the_job_handle() {
        let active = entries(SAMPLE);
        let all = entries(COMPLETED);
        let sessions = merge_listings(&active, &all);
        assert_eq!(sessions.len(), 4);
        let running = sessions
            .iter()
            .find(|s| s.key.native_session_id.starts_with("3f6a6553"))
            .unwrap();
        assert_eq!(
            running.runtime.handle,
            Some(RuntimeHandle::ClaudeJob {
                job_id: "3f6a6553".into()
            })
        );
        assert_eq!(running.title.as_deref(), Some("rust scaffolding"));
        assert_eq!(running.cwd, PathBuf::from("/Users/me/src/agnt"));
    }

    #[test]
    fn a_session_in_both_listings_is_not_duplicated() {
        let active = entries(SAMPLE);
        let sessions = merge_listings(&active, &active);
        assert_eq!(sessions.len(), 3);
    }

    /// A fake `claude`: `SAMPLE` is active, `COMPLETED` only shows with
    /// `--all`, and every other command is recorded.
    fn fake_claude(dir: &Path) -> (ClaudeAdapter, PathBuf) {
        let log = dir.join("calls");
        let bin = dir.join("claude");
        let all = format!(
            "{},{}",
            SAMPLE.trim().trim_end_matches(']'),
            COMPLETED.trim().trim_start_matches('[')
        );
        let script = format!(
            "#!/bin/sh\nif [ \"$1\" = agents ]; then\n  if [ \"$3\" = --all ]; then cat <<'EOF'\n{all}\nEOF\n  else cat <<'EOF'\n{SAMPLE}\nEOF\n  fi\nelse echo \"$@\" >> {}; fi\n",
            log.display()
        );
        std::fs::write(&bin, script).unwrap();
        let mut perms = std::fs::metadata(&bin).unwrap().permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
        std::fs::set_permissions(&bin, perms).unwrap();
        (ClaudeAdapter::with_binary(bin), log)
    }

    #[tokio::test]
    async fn delete_stops_an_active_session_first_and_removes_a_finished_one() {
        let dir = tempfile::tempdir().unwrap();
        let (a, log) = fake_claude(dir.path());

        let active = SessionKey::new(Provider::Claude, "5175105c-ec25-4624-a2f9-9addbe8d6ec3");
        a.delete(&active).await.unwrap();
        assert_eq!(
            std::fs::read_to_string(&log).unwrap(),
            "stop 5175105c\nrm 5175105c\n"
        );

        std::fs::remove_file(&log).unwrap();
        let finished = SessionKey::new(Provider::Claude, "98f57e7a-80ed-4212-b681-88cd88424c6c");
        a.delete(&finished).await.unwrap();
        assert_eq!(std::fs::read_to_string(&log).unwrap(), "rm 98f57e7a\n");
    }

    /// A fake `claude` whose active listing is the file `active.json`, so
    /// commands can change it: `stop` empties it when `stop_clears`, and
    /// `--bg --resume <id>` lists `<id>` as working. Every other command is
    /// recorded with the directory it ran in.
    fn stateful_claude(dir: &Path, active: &str, stop_clears: bool) -> (ClaudeAdapter, PathBuf) {
        let log = dir.join("calls");
        let bin = dir.join("claude");
        std::fs::write(dir.join("active.json"), active).unwrap();
        std::fs::write(dir.join("all.json"), COMPLETED).unwrap();
        let clear = if stop_clears {
            format!("echo '[]' > {}/active.json", dir.display())
        } else {
            ":".into()
        };
        let script = format!(
            r#"#!/bin/sh
d={d}
if [ "$1" = agents ]; then
  if [ "$3" = --all ]; then cat $d/all.json; else cat $d/active.json; fi
  exit 0
fi
echo "$* @ $(pwd -P)" >> {log}
case "$1" in
  stop) {clear} ;;
  --bg) echo "[{{\"id\":\"n1\",\"sessionId\":\"$3\",\"kind\":\"background\",\"state\":\"working\"}}]" > $d/active.json; echo n1 ;;
esac
"#,
            d = dir.display(),
            log = log.display(),
        );
        std::fs::write(&bin, script).unwrap();
        let mut perms = std::fs::metadata(&bin).unwrap().permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
        std::fs::set_permissions(&bin, perms).unwrap();
        let mut a = ClaudeAdapter::with_binary(bin);
        a.settle = Duration::from_millis(300);
        (a, log)
    }

    fn reply_to(dir: &Path, confirmed: bool) -> ReplyRequest {
        ReplyRequest {
            text: "  carry on with the tests  ".into(),
            cwd: dir.to_path_buf(),
            confirmed,
        }
    }

    fn calls(log: &Path) -> String {
        std::fs::read_to_string(log).unwrap_or_default()
    }

    #[tokio::test]
    async fn reply_continues_a_stopped_session_in_its_directory() {
        let dir = tempfile::tempdir().unwrap();
        let (a, log) = stateful_claude(dir.path(), SAMPLE, true);
        let key = SessionKey::new(Provider::Claude, "98f57e7a-80ed-4212-b681-88cd88424c6c");
        let out = a.reply(&key, reply_to(dir.path(), false)).await.unwrap();
        assert!(
            matches!(&out, ReplyOutcome::Sent { note } if note.contains("continues")),
            "{out:?}"
        );
        let here = dir.path().canonicalize().unwrap();
        assert_eq!(
            calls(&log),
            format!(
                "--bg --resume 98f57e7a-80ed-4212-b681-88cd88424c6c carry on with the tests @ {}\n",
                here.display()
            )
        );
    }

    #[tokio::test]
    async fn reply_refuses_a_session_that_works_waits_or_runs_in_a_terminal() {
        let dir = tempfile::tempdir().unwrap();
        let (a, log) = stateful_claude(dir.path(), SAMPLE, true);
        for id in [
            "3f6a6553-7021-4f78-b4fc-5803a9340fe9", // working
            "5175105c-ec25-4624-a2f9-9addbe8d6ec3", // blocked
        ] {
            let err = a
                .reply(&SessionKey::new(Provider::Claude, id), reply_to(dir.path(), true))
                .await
                .unwrap_err();
            assert!(
                err.is_unsupported() && err.to_string().contains("attach"),
                "{err}"
            );
        }
        let (a, _) = stateful_claude(dir.path(), WITH_INTERACTIVE, true);
        let key = SessionKey::new(Provider::Claude, "7c0e5c1a-1111-4222-8333-944455556666");
        let err = a.reply(&key, reply_to(dir.path(), true)).await.unwrap_err();
        assert!(err.to_string().contains("interactively"), "{err}");
        assert_eq!(calls(&log), "", "nothing was run");
    }

    #[tokio::test]
    async fn reply_to_an_idle_job_asks_then_stops_and_continues_it() {
        let dir = tempfile::tempdir().unwrap();
        let (a, log) = stateful_claude(dir.path(), SAMPLE, true);
        let key = SessionKey::new(Provider::Claude, "450b4952-286f-4761-a89b-33d40a4fad2e");
        let out = a.reply(&key, reply_to(dir.path(), false)).await.unwrap();
        assert!(
            matches!(&out, ReplyOutcome::Confirm { question } if question.contains("stops it")),
            "{out:?}"
        );
        assert_eq!(calls(&log), "", "asking changes nothing");

        let out = a.reply(&key, reply_to(dir.path(), true)).await.unwrap();
        assert!(matches!(out, ReplyOutcome::Sent { .. }), "{out:?}");
        let lines: Vec<String> = calls(&log)
            .lines()
            .map(|l| l.split(" @ ").next().unwrap().to_string())
            .collect();
        assert_eq!(
            lines,
            [
                "stop 450b4952",
                "--bg --resume 450b4952-286f-4761-a89b-33d40a4fad2e carry on with the tests"
            ]
        );
    }

    #[tokio::test]
    async fn reply_sends_nothing_when_the_stopped_job_stays_listed() {
        let dir = tempfile::tempdir().unwrap();
        let (a, log) = stateful_claude(dir.path(), SAMPLE, false);
        let key = SessionKey::new(Provider::Claude, "450b4952-286f-4761-a89b-33d40a4fad2e");
        let err = a.reply(&key, reply_to(dir.path(), true)).await.unwrap_err();
        assert!(matches!(err, AdapterError::Timeout { .. }), "{err}");
        assert!(!calls(&log).contains("--resume"), "{}", calls(&log));
    }

    #[tokio::test]
    async fn reply_starting_with_a_dash_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let (a, log) = stateful_claude(dir.path(), SAMPLE, true);
        let key = SessionKey::new(Provider::Claude, "98f57e7a-80ed-4212-b681-88cd88424c6c");
        let mut req = reply_to(dir.path(), true);
        req.text = "--help".into();
        assert!(a.reply(&key, req).await.unwrap_err().is_unsupported());
        assert_eq!(calls(&log), "");
    }

    #[tokio::test]
    async fn missing_binary_is_unsupported_everywhere() {
        let a = ClaudeAdapter {
            binary: None,
            settle: STOP_SETTLE,
        };
        let caps = a.capabilities().await;
        for op in Operation::ALL {
            assert!(!caps.get(op).is_supported(), "{op:?}");
        }
        assert!(a.discover().await.unwrap_err().is_unsupported());
        assert!(
            a.attach(&SessionKey::new(Provider::Claude, "x"))
                .await
                .unwrap_err()
                .is_unsupported()
        );
    }

    #[test]
    fn attach_note_names_the_way_back_to_agnt() {
        assert!(ATTACH_NOTE.contains("Ctrl+Z to come back to agnt"));
    }

    #[tokio::test]
    async fn resume_uses_the_conversation_uuid_not_the_short_handle() {
        let a = ClaudeAdapter::with_binary("/usr/bin/true");
        let key = SessionKey::new(Provider::Claude, "5175105c-ec25-4624-a2f9-9addbe8d6ec3");
        let plan = a.resume(&key, Path::new("/Users/me/src/reed")).await.unwrap();
        assert_eq!(
            plan.args,
            vec!["--resume", "5175105c-ec25-4624-a2f9-9addbe8d6ec3"]
        );
        // Claude files conversations by project directory, so it must run there.
        assert_eq!(plan.cwd.as_deref(), Some(Path::new("/Users/me/src/reed")));
    }

    #[tokio::test]
    async fn start_without_a_prompt_is_refused() {
        let a = ClaudeAdapter::with_binary("/usr/bin/true");
        let err = a
            .start(StartRequest {
                operation_id: "op".into(),
                cwd: "/tmp".into(),
                prompt: None,
            })
            .await
            .unwrap_err();
        assert!(err.to_string().contains("needs an initial prompt"));
    }
}
