//! In-memory state and the single event loop. Every UI state change goes
//! through `App`; provider calls run in background tasks and come back as
//! `AppEvent`s, so drawing never waits on I/O. Metadata writes are local
//! file operations and happen inline.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use crossterm::event::{
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use tokio::sync::mpsc;
use tokio::task::JoinSet;

use crate::approval::{self, Answer, Pending};
use crate::inferred::{self, InferredLinks};
use crate::model::{
    Origin, Provider, Runtime, RuntimeState, Session, SessionKey, SessionMeta, SessionView, View, Workspace,
    session::sort_views,
};
use crate::providers::{
    Adapter, AdapterError, AttachPlan, Discovery, ReplyOutcome, ReplyRequest, RuntimeUpdate, StartOutcome,
    StartRequest,
};
use crate::shell::{self, PtyShell};
use crate::storage::{self, CacheStore, MetadataStore, Paths};
use crate::terminal::{self, InputGate, TerminalGuard};
use crate::transcript::Turn;
use crate::ui;
use crate::workspace::Workspaces;

/// Results of background work, delivered to the event loop.
#[derive(Debug)]
pub enum AppEvent {
    Discovered {
        provider: Provider,
        result: Result<Discovery, AdapterError>,
    },
    /// Runtime state for `keys`, from a provider the timer polls with
    /// `observe`. A key missing from the result is no longer seen running.
    Observed {
        keys: Vec<SessionKey>,
        result: Result<Vec<RuntimeUpdate>, AdapterError>,
    },
    RefreshDone,
    Previewed {
        key: SessionKey,
        result: Result<Option<String>, AdapterError>,
    },
    Conversed {
        key: SessionKey,
        result: Result<Vec<Turn>, AdapterError>,
    },
    Started {
        provider: Provider,
        cwd: PathBuf,
        result: Result<StartOutcome, AdapterError>,
    },
    Deleted {
        key: SessionKey,
        result: Result<(), AdapterError>,
    },
    /// What `attach` or `resume` returned for `key`, asked off the event
    /// loop so the list keeps drawing while the provider is asked.
    Planned {
        key: SessionKey,
        /// The token `begin_opening` gave this open.
        token: u64,
        result: Result<AttachPlan, AdapterError>,
    },
    /// What `reply` returned for `key`, which was sent `text`.
    Replied {
        key: SessionKey,
        text: String,
        result: Result<ReplyOutcome, AdapterError>,
    },
    /// The embedded shell wrote to its screen. Carries nothing: the screen
    /// itself lives behind the shell's own lock, and this only says "redraw".
    ShellDrew,
    /// Git facts for a working directory: `Ok(None)` outside a repository,
    /// `Err` when git could not say. `took` is how long git needed, which
    /// paces the next read.
    WorkspaceRead {
        cwd: PathBuf,
        git: Result<Option<Workspace>, AdapterError>,
        took: std::time::Duration,
    },
    /// The pull request `gh` suggests for `branch`, if one clearly belongs
    /// to it, for the session `key`.
    PrsLooked {
        key: SessionKey,
        branch: String,
        result: Result<Option<crate::model::Link>, AdapterError>,
    },
    /// A session's permission hook asked, or stopped asking.
    Approval(approval::Event),
}

/// How long Backspace or Delete has to rest after erasing prompt text before
/// it acts on the selected row. It has to outlast the delay before a held
/// key starts repeating, not just the repeat rate: holding the key on the
/// last character erases it with the press, and the first repeat follows
/// after that delay (about 500 to 660 ms by default on common systems).
const ERASE_SETTLE: Duration = Duration::from_millis(1200);

/// Said when a permission request is answered, or open, after its session
/// stopped waiting for it.
const STOPPED_WAITING: &str = "The session stopped waiting for this answer.";

/// How long a request nobody opens stays in the list before it goes back to
/// its session, so a list left on screen does not keep a session waiting
/// until its hook times out.
pub const APPROVAL_UNOPENED: Duration = Duration::from_secs(30);
/// How long an open dialog holds its request, kept under the hook timeout
/// the README suggests, so the session gets its own dialog rather than a
/// timed-out hook when the user has walked away.
pub const APPROVAL_OPEN: Duration = Duration::from_secs(90);
/// The longest the list holds any request, however often its dialog is
/// opened and closed: well under the hooks' default timeout of 600 s.
pub const APPROVAL_HOLD_MAX: Duration = Duration::from_secs(120);
/// How long `y` and `n` are ignored after a permission dialog opens, so keys
/// typed for something else just before it appeared cannot answer it.
const APPROVAL_SETTLE: Duration = Duration::from_millis(300);

/// How many turns the conversation panel keeps; more than fit on screen.
const CONVERSATION_TURNS: usize = 40;

/// Lines the conversation panel moves per wheel step.
const CONVERSATION_WHEEL_LINES: u16 = 3;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderStatus {
    pub ok: bool,
    pub note: String,
    pub at: DateTime<Utc>,
}

/// What is taking keystrokes other than the always-live new-session prompt.
///
/// The prompt is not a mode: typing anywhere goes into it, after the agent
/// view this is modelled on. Everything here is an overlay that borrows the
/// keyboard until it is dismissed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Mode {
    Normal,
    Search,
    /// The full key list, opened with `?` on an empty prompt.
    Shortcuts,
    /// Delete on a row: permanent, so it asks first. `live` says the
    /// session will be stopped before it is deleted.
    DeleteDialog {
        key: SessionKey,
        live: bool,
    },
    /// Enter on a row whose state does not decide attach vs. resume.
    ChooseAction {
        key: SessionKey,
    },
    /// A session's permission request, opened from its row. `y` allows,
    /// `n` denies, Enter answers it in the session instead.
    Approval {
        id: u64,
    },
    /// A reply that has to change the session first, such as stopping an
    /// idle Claude job, says what and waits for Enter.
    ReplyConfirm {
        key: SessionKey,
        text: String,
        question: String,
    },
    QuitConfirm,
    Message(String),
}

/// What the new-session bar is holding: the task text and the agent. The
/// directory it starts in is `App::shell_cwd`, moved with `cd` in shell mode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewSession {
    pub buffer: String,
    pub provider: Provider,
    /// Where the caret is, counted in characters from the end of `buffer`.
    /// Counting from the end means 0 is "after the last character", so code
    /// that sets or clears `buffer` directly leaves the caret where typing
    /// expects it. Every edit clamps it first, so a stale value is harmless.
    back: usize,
}

impl NewSession {
    pub fn new(provider: Provider) -> Self {
        Self {
            buffer: String::new(),
            provider,
            back: 0,
        }
    }

    /// The caret's byte offset in `buffer`, which is where typing lands.
    pub fn cursor(&self) -> usize {
        let chars = self.buffer.chars().count();
        let at = chars - self.back.min(chars);
        self.buffer
            .char_indices()
            .nth(at)
            .map(|(i, _)| i)
            .unwrap_or(self.buffer.len())
    }

    fn set_cursor(&mut self, byte: usize) {
        self.back = self.buffer[byte..].chars().count();
    }

    pub fn insert(&mut self, c: char) {
        let at = self.cursor();
        self.buffer.insert(at, c);
        self.set_cursor(at + c.len_utf8());
    }

    /// Insert a run of text at the caret, as a paste does. Line breaks of
    /// any convention become `\n`, the prompt's own.
    pub fn insert_str(&mut self, text: &str) {
        let text = text.replace("\r\n", "\n").replace('\r', "\n");
        let at = self.cursor();
        self.buffer.insert_str(at, &text);
        self.set_cursor(at + text.len());
    }

    /// Delete the character before the caret.
    pub fn backspace(&mut self) {
        let at = self.cursor();
        if let Some((i, _)) = self.buffer[..at].char_indices().next_back() {
            self.buffer.remove(i);
            self.set_cursor(i);
        }
    }

    /// Delete the character under the caret.
    pub fn delete(&mut self) {
        let at = self.cursor();
        if at < self.buffer.len() {
            self.buffer.remove(at);
            self.set_cursor(at);
        }
    }

    /// Delete the word before the caret, and the spaces after it.
    pub fn delete_word(&mut self) {
        let at = self.cursor();
        let head = self.buffer[..at].trim_end();
        let cut = head.rfind([' ', '\n']).map(|i| i + 1).unwrap_or(0);
        self.buffer.replace_range(cut..at, "");
        self.set_cursor(cut);
    }

    pub fn clear(&mut self) {
        self.buffer.clear();
        self.back = 0;
    }

    pub fn left(&mut self) {
        let at = self.cursor();
        if let Some((i, _)) = self.buffer[..at].char_indices().next_back() {
            self.set_cursor(i);
        }
    }

    pub fn right(&mut self) {
        let at = self.cursor();
        if let Some(c) = self.buffer[at..].chars().next() {
            self.set_cursor(at + c.len_utf8());
        }
    }

    pub fn home(&mut self) {
        self.set_cursor(0);
    }

    pub fn end(&mut self) {
        self.back = 0;
    }
}

/// What the one text area at the bottom is. Task mode makes it agnt's own
/// prompt, which starts sessions. Shell mode makes it the user's shell,
/// running on a pseudo-terminal — the same box, in the same place, with a
/// different thing in it.
///
/// In shell mode every key goes to the shell, which is the point: tab
/// completion, abbreviations and line editing are the shell's, not agnt's
/// imitation of them. The one key agnt keeps is Shift+Tab, to come back.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum InputMode {
    #[default]
    Task,
    Shell,
}

/// Side effects requested by a key press; executed by the event loop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    Refresh,
    Attach(SessionKey),
    Resume(SessionKey),
    Delete(SessionKey),
    /// Send text into a session from the list.
    Reply {
        key: SessionKey,
        request: ReplyRequest,
    },
    Start {
        provider: Provider,
        request: StartRequest,
    },
    /// Start the embedded shell, sized to the text area it goes in.
    StartShell,
    /// Give the terminal to a command, then refresh. Used when a provider can
    /// only start interactively.
    RunPlan(Box<AttachPlan>),
    /// Give the terminal to an attach or resume plan the provider returned,
    /// then refresh, if the open `token` names is still wanted then.
    HandOver {
        token: u64,
        key: SessionKey,
        plan: Box<AttachPlan>,
    },
    /// Read these directories of live sessions with git.
    ReadWorkspaces(Vec<PathBuf>),
    /// Ask `gh` for the pull requests of these sessions' branches.
    LookUpPrs(Vec<inferred::Lookup>),
    /// Tell the terminal that sessions have started waiting on the user.
    Notify(String),
    Quit,
}

/// An attach or resume being prepared: which session, and the token its
/// plan must come back with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Opening {
    pub token: u64,
    pub key: SessionKey,
}

/// A group heading. The tallies let the repository view say what is inside a
/// group without expanding it, which is the whole point of grouping by repo.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct GroupHeader {
    pub label: String,
    pub count: usize,
    pub needs_you: usize,
    pub running: usize,
    pub idle: usize,
    pub resting: usize,
    /// True when every member is folded away, so the heading stands alone.
    pub collapsed: bool,
}

impl GroupHeader {
    fn tally(label: String, members: &[SessionView]) -> Self {
        let mut h = GroupHeader {
            label,
            count: members.len(),
            ..Default::default()
        };
        for v in members {
            match v.state() {
                RuntimeState::WaitingApproval | RuntimeState::WaitingInput => h.needs_you += 1,
                RuntimeState::Running | RuntimeState::Starting => h.running += 1,
                RuntimeState::Idle => h.idle += 1,
                _ => h.resting += 1,
            }
        }
        h
    }
}

/// A rendered list line. `SessionView` is boxed to keep the row enum small,
/// since a full list allocates one entry per session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ListRow {
    Group(GroupHeader),
    Session(Box<SessionView>),
}

/// The screen cells one session row occupies in the list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RowHit {
    pub area: ratatui::layout::Rect,
    pub key: SessionKey,
}

/// How far the conversation panel is scrolled back, and for which session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConversationScroll {
    pub key: SessionKey,
    /// Lines between the bottom of the panel and the newest line.
    pub back: u16,
}

pub struct App {
    sessions: BTreeMap<SessionKey, Session>,
    metas: BTreeMap<SessionKey, SessionMeta>,
    /// Set when metadata.json is corrupt or newer; editing is disabled.
    pub metadata_error: Option<String>,
    pub provider_status: BTreeMap<Provider, ProviderStatus>,
    pub view: View,
    pub query: String,
    /// Whether hidden rows are listed. Ctrl+O sets it together with
    /// `show_history`; `agnt list --hidden` sets it alone.
    pub show_hidden: bool,
    /// Whether stopped sessions and saved history are listed. Off by default:
    /// they outnumber live work heavily, and Ctrl+O brings them back.
    pub show_history: bool,
    pub selected: Option<SessionKey>,
    pub mode: Mode,
    pub refreshing: bool,
    /// When the refresh in flight asked for its listings. A row created after
    /// that, such as one just started, cannot be in its answer, so a missing
    /// row is not evidence that it is gone.
    refresh_started_at: Option<DateTime<Utc>>,
    /// A refresh was asked for while one was in flight. Its answer may predate
    /// whatever prompted the ask, so another runs when it finishes.
    refresh_queued: bool,
    /// The refresh in flight was started by the timer, not by the user or
    /// by something agnt did. It is not announced in the header, which would
    /// otherwise blink every few seconds, and does not rewrite the cache.
    refresh_quiet: bool,
    /// When the last refresh finished, for spacing the timer's refreshes.
    last_refresh_done: Option<Instant>,
    pub cache_saved_at: Option<DateTime<Utc>>,
    pub should_quit: bool,
    /// Keys a preview has already been requested for, so a slow or empty
    /// answer is not asked for again on every redraw.
    preview_requested: BTreeSet<SessionKey>,
    /// Recent turns for the conversation panel, by session.
    pub conversations: BTreeMap<SessionKey, Vec<Turn>>,
    /// The session whose turns were last asked for, so each selection reads
    /// its transcript once.
    conversation_asked: Option<SessionKey>,
    /// The selected session's state when its conversation was last asked
    /// for. A refresh that changes it reads the conversation again, so the
    /// turn a session wrote as it finished is not missed.
    conversation_state: Option<RuntimeState>,
    /// The session whose conversation is being read. Another read of it
    /// waits for this one, so replies cannot land out of order.
    conversation_reading: Option<SessionKey>,
    /// Sessions deleted while a refresh was in flight. Its listing may have
    /// been taken before the delete, so it must not bring them back.
    deleted_during_refresh: BTreeSet<SessionKey>,
    /// Whether each session's last state a listing reported in this run was
    /// waiting on the user. A session that moves from not waiting to waiting
    /// is news; one first seen waiting, as when agnt starts, is not.
    waiting: BTreeMap<SessionKey, bool>,
    /// Sessions that started waiting on the user since the last notice.
    started_waiting: Vec<SessionKey>,
    /// The new-session prompt, always live. Typing goes here in task mode.
    pub draft: NewSession,
    /// Whether the text area is taking a task or a `cd`.
    pub input_mode: InputMode,
    /// Where a new session starts. Follows the embedded shell.
    pub shell_cwd: PathBuf,
    /// When the shell's directory was last read, so a per-frame poll does
    /// not spawn `lsof` on every keystroke.
    last_cwd_poll: Option<std::time::Instant>,
    /// The embedded shell, once shell mode has been opened.
    pub pty: Option<PtyShell>,
    /// Where each session row was drawn last frame, so a click can be
    /// mapped back to the session under it. Written by the draw, which only
    /// borrows the app, hence the cell.
    pub list_hits: std::cell::RefCell<Vec<RowHit>>,
    /// Where the conversation panel was drawn last frame, empty when it was
    /// not, so the wheel over it scrolls it and not the list.
    pub conversation_area: std::cell::Cell<ratatui::layout::Rect>,
    /// Set while the panel is scrolled back from the newest turn. The draw
    /// knows how many lines there are, so it clamps this, and clears it at
    /// the newest turn or when another session is selected.
    pub conversation_scroll: std::cell::RefCell<Option<ConversationScroll>>,
    /// Why the shell could not be started, if it could not.
    pub notice: Option<String>,
    /// The attach or resume being prepared off the event loop, if any.
    opening: Option<Opening>,
    /// The last token handed out, so each open is told apart.
    open_tokens: u64,
    /// "opening …" or why an open was dropped, shown in the footer over
    /// `notice` without replacing it.
    opening_note: Option<String>,
    /// The session a reply is on its way to. One at a time, so a second
    /// Ctrl+S cannot send the same text twice.
    replying: Option<SessionKey>,
    /// When the last key of a run of Backspace / Delete presses that began by
    /// erasing prompt text landed. Holding the key down repeats it, and the
    /// repeats must not spill over into deleting the selected session once
    /// the text is gone. See `ERASE_SETTLE`.
    erase_run: Option<Instant>,
    /// What git says about the directories live sessions run in. It
    /// describes a directory, not a conversation, so it is kept apart from
    /// the sessions, joined in when a row is drawn, and never cached: nothing
    /// shown predates this run.
    workspaces: Workspaces,
    /// The pull requests `gh` suggests for live sessions, from the branch in
    /// `workspaces`. Joined in when a row is drawn, never stored.
    inferred: InferredLinks,
    /// Whether `gh` is installed, so lookups are worth offering. Set by the
    /// event loop; off elsewhere (`agnt list`, tests).
    pub gh: bool,
    /// Permission requests the sessions' hooks are holding open, oldest
    /// first. Each holds the only line back to its hook, so dropping one
    /// answers it with "no decision" and the tool asks the user itself.
    approvals: Vec<Pending>,
    /// Whether the terminal says agnt has the user's focus. Requests are held
    /// only then: a session in another terminal the user has turned to must
    /// show its own prompt. A terminal that never reports focus is taken as
    /// focused.
    focused: bool,
    /// When the permission dialog last opened. See `APPROVAL_SETTLE`.
    approval_opened: Option<Instant>,
    /// The terminal's size, as of the last frame or resize. Allowing what
    /// the user could not read is not allowed, and whether a request fits
    /// is worked out for this size, as drawing does.
    screen: ratatui::layout::Rect,
    /// Providers whose permission requests Enter answers by attaching to
    /// the session: those whose adapters can attach, except Codex (see
    /// `run_tui`). Enter on another's request leaves it to the terminal the
    /// session runs in. Enter on a live row attaches whatever this says.
    attachable: BTreeSet<Provider>,
    store: MetadataStore,
    cache: CacheStore,
}

impl App {
    /// Load metadata and the cached list. Cached states are shown as the
    /// previous observation (Unknown + last known), never as confirmed.
    pub fn load(paths: &Paths) -> Self {
        let store = MetadataStore::new(paths);
        let cache = CacheStore::new(paths);
        let (metas, metadata_error) = match store.load() {
            Ok(file) => (file.by_key(), None),
            Err(e) => (BTreeMap::new(), Some(e.to_string())),
        };
        let (mut sessions, cache_saved_at): (BTreeMap<SessionKey, Session>, _) = match cache.load() {
            Some(c) => (
                c.sessions.into_iter().map(|s| (s.key.clone(), s)).collect(),
                Some(c.saved_at),
            ),
            None => (BTreeMap::new(), None),
        };
        for s in sessions.values_mut() {
            s.runtime.mark_stale("previous observation (cache)");
        }
        let mut app = Self {
            sessions,
            metas,
            metadata_error,
            provider_status: BTreeMap::new(),
            view: View::default(),
            query: String::new(),
            show_hidden: false,
            show_history: false,
            selected: None,
            mode: Mode::Normal,
            refreshing: false,
            refresh_started_at: None,
            refresh_queued: false,
            refresh_quiet: false,
            last_refresh_done: None,
            cache_saved_at,
            should_quit: false,
            preview_requested: BTreeSet::new(),
            conversations: BTreeMap::new(),
            conversation_asked: None,
            conversation_state: None,
            conversation_reading: None,
            deleted_during_refresh: BTreeSet::new(),
            waiting: BTreeMap::new(),
            started_waiting: Vec::new(),
            draft: NewSession::new(Provider::Claude),
            input_mode: InputMode::default(),
            shell_cwd: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            pty: None,
            last_cwd_poll: None,
            list_hits: Default::default(),
            conversation_area: Default::default(),
            conversation_scroll: Default::default(),
            notice: None,
            opening: None,
            open_tokens: 0,
            opening_note: None,
            replying: None,
            erase_run: None,
            workspaces: Workspaces::default(),
            inferred: InferredLinks::default(),
            gh: false,
            approvals: Vec::new(),
            focused: true,
            approval_opened: None,
            screen: Default::default(),
            attachable: BTreeSet::new(),
            store,
            cache,
        };
        app.ensure_selection();
        app
    }

    pub fn session_count(&self) -> usize {
        self.sessions.len()
    }

    pub fn hidden_count(&self) -> usize {
        self.views().iter().filter(|v| v.is_hidden()).count()
    }

    /// Every known session joined with its metadata (default when absent).
    pub fn views(&self) -> Vec<SessionView> {
        self.sessions.values().map(|s| self.view(s)).collect()
    }

    /// A session joined with its metadata and, while it is live, listed
    /// work, what git last said about its directory. A finished conversation
    /// is not described by whatever its directory holds today.
    fn view(&self, s: &Session) -> SessionView {
        let mut session = s.clone();
        // A request its hook is holding is a wait on the user seen first
        // hand, whatever the last listing said.
        if let Some(p) = self.approval_for(&s.key) {
            let since = chrono::TimeDelta::from_std(p.asked.elapsed()).unwrap_or_default();
            session.runtime = Runtime::observed(
                RuntimeState::WaitingApproval,
                "permission hook",
                Utc::now() - since,
            );
        }
        SessionView {
            session,
            meta: self.meta_for(&s.key),
            workspace: self
                .is_live_listed(s)
                .then(|| self.workspaces.get(&s.cwd).cloned())
                .flatten(),
            inferred: self
                .is_live_listed(s)
                .then(|| self.inferred.get(&s.key).cloned())
                .flatten(),
        }
    }

    /// Whether the list takes permission requests now: only while it has
    /// the terminal's focus. The listener passes the others back itself.
    pub fn takes_requests(&self) -> bool {
        self.focused
    }

    /// Whether Enter on `provider`'s request can attach to the session.
    pub fn can_attach(&self, provider: Provider) -> bool {
        self.attachable.contains(&provider)
    }

    /// As the adapters would say on startup.
    #[cfg(test)]
    pub fn let_attach(&mut self, provider: Provider) {
        self.attachable.insert(provider);
    }

    /// When the next request is due to go back to its session.
    pub fn next_give_back(&self) -> Option<Instant> {
        self.approvals.iter().filter_map(|p| p.give_back_at).min()
    }

    /// Give back every request that has waited its time: `APPROVAL_UNOPENED`
    /// on its row, `APPROVAL_OPEN` in its dialog.
    pub fn give_back_due(&mut self) {
        let now = Instant::now();
        let (due, kept): (Vec<_>, Vec<_>) = std::mem::take(&mut self.approvals)
            .into_iter()
            .partition(|p| p.give_back_at.is_some_and(|at| now >= at));
        self.approvals = kept;
        if due.is_empty() {
            return;
        }
        let open = due.iter().any(|p| self.mode == (Mode::Approval { id: p.id }));
        for p in due {
            self.asked_again(&p.key);
            p.answer(Answer::Pass);
        }
        if open {
            self.mode = Mode::Message(format!(
                "This request went back to its session after {} s open, and it asks there.",
                APPROVAL_OPEN.as_secs()
            ));
        } else {
            self.notice = Some(
                "a permission request nobody opened went back to its session, which asks it there".into(),
            );
        }
    }

    /// The terminal will not say when the user turns away (tmux with
    /// `focus-events off`), so agnt cannot tell nobody sees a request: they
    /// stay in their sessions unless a focus report arrives after all.
    fn without_focus_reports(&mut self) {
        self.focused = false;
        self.notice = Some("tmux focus-events is off, so permission requests stay in their sessions".into());
    }

    /// The oldest permission request `key`'s hook is holding open.
    pub fn approval_for<'a>(&'a self, key: &'a SessionKey) -> Option<&'a Pending> {
        self.approvals_for(key).next()
    }

    /// Every request `key`'s hooks are holding open, oldest first. The
    /// listener says when a hook stops waiting, and the request goes then.
    pub fn approvals_for<'a>(&'a self, key: &'a SessionKey) -> impl Iterator<Item = &'a Pending> {
        self.approvals.iter().filter(move |p| &p.key == key)
    }

    pub fn approval_by_id(&self, id: u64) -> Option<&Pending> {
        self.approvals.iter().find(|p| p.id == id)
    }

    /// Answer one request and let its hook go. A hook that went away in the
    /// meantime got nothing, and the user is told so.
    fn answer(&mut self, id: u64, answer: Answer) {
        let Some(i) = self.approvals.iter().position(|p| p.id == id) else {
            return;
        };
        let p = self.approvals.remove(i);
        if !p.is_open() {
            self.mode = Mode::Message(STOPPED_WAITING.into());
        }
        p.answer(answer);
    }

    /// Hand every request back to its session's own dialog. Called when the
    /// terminal goes to a session: nobody sees the list then, and the
    /// session being attached to must show its prompt. `why` goes in the
    /// footer when any request was waiting.
    pub fn release_approvals(&mut self, why: Option<&str>) {
        if self.approvals.is_empty() {
            return;
        }
        for p in std::mem::take(&mut self.approvals) {
            if why.is_some() {
                self.asked_again(&p.key);
            }
            p.answer(Answer::Pass);
        }
        if matches!(self.mode, Mode::Approval { .. }) {
            self.mode = Mode::Normal;
        }
        if let Some(why) = why {
            self.notice = Some(why.to_string());
        }
    }

    /// Take a request only for a session the list shows, where the user can
    /// see it. Any other is passed straight back to its tool. Returns
    /// whether it was taken.
    fn take_approval(&mut self, mut p: Pending) -> bool {
        let hidden = self.metas.get(&p.key).is_some_and(|m| m.is_hidden());
        if !p.is_open() {
            return false;
        }
        if !self.takes_requests() || !self.sessions.contains_key(&p.key) || hidden {
            p.answer(Answer::Pass);
            return false;
        }
        p.hold();
        Self::hold_for(&mut p, APPROVAL_UNOPENED);
        // Already news: the next listing saying it waits is not.
        self.waiting.insert(p.key.clone(), true);
        self.approvals.push(p);
        true
    }

    /// Open the dialog for one request.
    fn open_approval(&mut self, id: u64) {
        self.mode = Mode::Approval { id };
        self.approval_opened = Some(Instant::now());
        if let Some(p) = self.approvals.iter_mut().find(|p| p.id == id) {
            Self::hold_for(p, APPROVAL_OPEN);
        }
    }

    /// The session stopped asking: it was answered there, stopped, or its
    /// hook timed out.
    fn withdraw_approval(&mut self, id: u64) {
        self.approvals.retain(|p| p.id != id);
        if self.mode == (Mode::Approval { id }) {
            self.mode = Mode::Message(STOPPED_WAITING.into());
        }
    }

    /// Keys known from either the cache or metadata (for ID resolution).
    pub fn known_keys(&self) -> Vec<SessionKey> {
        let mut keys: BTreeSet<SessionKey> = self.sessions.keys().cloned().collect();
        keys.extend(self.metas.keys().cloned());
        keys.into_iter().collect()
    }

    pub fn meta_for(&self, key: &SessionKey) -> SessionMeta {
        self.metas
            .get(key)
            .cloned()
            .unwrap_or_else(|| SessionMeta::new(key.clone()))
    }

    /// Filtered, sorted rows with group headers. The hidden filter is applied
    /// here, after discovery, so a background refresh cannot resurrect a row.
    pub fn rows(&self) -> Vec<ListRow> {
        let mut views: Vec<SessionView> = self
            .views()
            .into_iter()
            .filter(|v| self.show_hidden || !v.is_hidden())
            .filter(|v| v.matches_query(&self.query))
            .collect();
        sort_views(&mut views, self.view == View::Workflow);
        if self.view == View::Repository {
            // Order repositories by what is in them, not by name: the repo
            // holding something that needs you comes first, then the most
            // recently active. Alphabetical order buries the repos you are
            // working in under whichever ones happen to sort early.
            let mut rank: BTreeMap<String, (u8, Option<DateTime<Utc>>)> = BTreeMap::new();
            for v in &views {
                let entry = rank
                    .entry(v.repo())
                    .or_insert((u8::MAX, v.session.last_activity_at));
                entry.0 = entry.0.min(v.state().sort_rank());
                entry.1 = entry.1.max(v.session.last_activity_at);
            }
            views.sort_by(|a, b| {
                let ra = rank.get(&a.repo()).copied().unwrap_or((u8::MAX, None));
                let rb = rank.get(&b.repo()).copied().unwrap_or((u8::MAX, None));
                ra.0.cmp(&rb.0)
                    .then_with(|| rb.1.cmp(&ra.1))
                    .then_with(|| a.repo().cmp(&b.repo()))
                    .then_with(|| a.state().sort_rank().cmp(&b.state().sort_rank()))
                    .then_with(|| b.session.last_activity_at.cmp(&a.session.last_activity_at))
                    .then_with(|| a.session.key.cmp(&b.session.key))
            });
        }

        // Group first so each header can tally what is inside it.
        let mut groups: Vec<(String, Vec<SessionView>)> = Vec::new();
        for v in views {
            let label = self.group_label(&v);
            match groups.last_mut() {
                Some((current, members)) if *current == label => members.push(v),
                _ => groups.push((label, vec![v])),
            }
        }

        let mut rows = Vec::new();
        for (label, members) in groups {
            // The heading tallies every member, folded or not, so a collapsed
            // group still says how much is inside it.
            let mut header = GroupHeader::tally(label, &members);
            let shown: Vec<SessionView> = members.into_iter().filter(|v| !self.is_folded(v)).collect();
            header.collapsed = shown.is_empty();
            rows.push(ListRow::Group(header));
            rows.extend(shown.into_iter().map(|v| ListRow::Session(Box::new(v))));
        }
        rows
    }

    /// True when a provider's last fetch failed. Only then is it worth a line
    /// at the bottom of the screen; a working provider says nothing.
    pub fn has_provider_problem(&self) -> bool {
        self.provider_status.values().any(|s| !s.ok)
    }

    /// Counts for the header, in list order: how many need you, are working,
    /// and so on, with folded history last.
    pub fn state_summary(&self) -> Vec<(Option<RuntimeState>, usize)> {
        let mut live: BTreeMap<u8, (Option<RuntimeState>, usize)> = BTreeMap::new();
        let mut folded = 0usize;
        for v in self.views() {
            if !self.show_hidden && v.is_hidden() {
                continue;
            }
            if self.is_folded(&v) {
                folded += 1;
                continue;
            }
            let state = v.state();
            let entry = live.entry(state.sort_rank()).or_insert((Some(state), 0));
            entry.1 += 1;
        }
        let mut out: Vec<(Option<RuntimeState>, usize)> = live.into_values().collect();
        if folded > 0 {
            // Folded rows have no one state, so they get no glyph and no
            // state's word — the caller supplies the one that fits.
            out.push((None, folded));
        }
        out
    }

    /// Sessions currently listed, and how many are folded away behind `z`.
    /// History is folded away unless asked for, except the row under the
    /// cursor: stopping a session must not take it out from under the next
    /// key, which is usually delete.
    fn is_folded(&self, v: &SessionView) -> bool {
        !self.show_history && v.is_history() && self.selected.as_ref() != Some(&v.session.key)
    }

    pub fn shown_and_folded(&self) -> (usize, usize) {
        let visible: Vec<SessionView> = self
            .views()
            .into_iter()
            .filter(|v| self.show_hidden || !v.is_hidden())
            .filter(|v| v.matches_query(&self.query))
            .collect();
        let folded = visible.iter().filter(|v| self.is_folded(v)).count();
        (visible.len() - folded, folded)
    }

    fn group_label(&self, v: &SessionView) -> String {
        match self.view {
            View::Status => match v.state() {
                RuntimeState::WaitingApproval | RuntimeState::WaitingInput => "Needs you".to_string(),
                s => s.label().to_string(),
            },
            View::Workflow => v.workflow().label().to_string(),
            View::Repository => v.repo(),
        }
    }

    pub fn session_keys_in_order(&self) -> Vec<SessionKey> {
        self.rows()
            .into_iter()
            .filter_map(|r| match r {
                ListRow::Session(v) => Some(v.session.key),
                ListRow::Group(_) => None,
            })
            .collect()
    }

    /// Where a session's CLI should run: its own directory. A session agnt
    /// no longer lists runs where agnt does, as everything did before.
    pub fn session_cwd(&self, key: &SessionKey) -> PathBuf {
        self.sessions
            .get(key)
            .map_or_else(|| PathBuf::from("."), |s| s.cwd.clone())
    }

    pub fn selected_view(&self) -> Option<SessionView> {
        self.view_of(self.selected.as_ref()?)
    }

    /// A session named as the list names it, for the footer: its title,
    /// or its short id when it is no longer listed.
    fn session_name(&self, key: &SessionKey) -> String {
        self.view_of(key)
            .map(|v| crate::model::text::truncate_to_width(&v.title().0, 40))
            .unwrap_or_else(|| key.short_id())
    }

    pub fn view_of(&self, key: &SessionKey) -> Option<SessionView> {
        Some(self.view(self.sessions.get(key)?))
    }

    /// Keep the selection on the same key when rows change; fall back to the
    /// first row when it disappeared.
    fn ensure_selection(&mut self) {
        self.ensure_selection_near(&[]);
    }

    /// As [`Self::ensure_selection`], but when the selected row disappeared,
    /// take the nearest row that was below it in `before` (the order the user
    /// last saw), or above it at the end. A refresh the user did not ask for
    /// must not throw the cursor back to the top of the list.
    fn ensure_selection_near(&mut self, before: &[SessionKey]) {
        let keys = self.session_keys_in_order();
        let Some(sel) = &self.selected else {
            self.selected = keys.first().cloned();
            return;
        };
        if keys.contains(sel) {
            return;
        }
        let neighbour = before.iter().position(|k| k == sel).and_then(|i| {
            let (above, below) = (&before[..i], &before[i + 1..]);
            below
                .iter()
                .chain(above.iter().rev())
                .find(|k| keys.contains(k))
                .cloned()
        });
        self.selected = neighbour.or_else(|| keys.first().cloned());
    }

    /// Move the cursor, wrapping at both ends: past the last row is the first.
    /// A list you scroll through repeatedly should not need a key to get back
    /// to the top.
    fn move_selection(&mut self, delta: isize) {
        let keys = self.session_keys_in_order();
        if keys.is_empty() {
            self.selected = None;
            return;
        }
        let len = keys.len() as isize;
        let current = self
            .selected
            .as_ref()
            .and_then(|k| keys.iter().position(|x| x == k))
            .unwrap_or(0) as isize;
        let next = (current + delta).rem_euclid(len) as usize;
        self.selected = Some(keys[next].clone());
    }

    /// The provider deleted the session: forget it, and what agnt kept about it.
    pub fn apply_deleted(&mut self, key: SessionKey, result: Result<(), AdapterError>) {
        match result {
            Ok(()) => {
                if self.opening.as_ref().is_some_and(|o| o.key == key) {
                    self.cancel_opening("the session was deleted");
                }
                // Keep the user's place in the list: the next row takes the
                // deleted one's place, or the previous one at the end.
                if self.selected.as_ref() == Some(&key) {
                    let order = self.session_keys_in_order();
                    self.selected = order.iter().position(|k| k == &key).and_then(|i| {
                        order
                            .get(i + 1)
                            .or_else(|| i.checked_sub(1).and_then(|j| order.get(j)))
                            .cloned()
                    });
                }
                if self.refreshing {
                    self.deleted_during_refresh.insert(key.clone());
                }
                self.sessions.remove(&key);
                self.metas.remove(&key);
                let forgot = match &self.metadata_error {
                    Some(err) => Err(format!("cannot edit metadata: {err}")),
                    None => storage::forget(&self.store, &self.cache, &key).map_err(|e| e.to_string()),
                };
                if let Err(e) = forgot {
                    self.mode = Mode::Message(format!("deleted, but agnt's record of it stayed: {e}"));
                }
            }
            Err(e) => self.mode = Mode::Message(format!("cannot delete: {e}")),
        }
        self.ensure_selection();
    }

    // ----- provider results -----------------------------------------------

    pub fn apply_discovery(&mut self, provider: Provider, result: Result<Discovery, AdapterError>) {
        let now = Utc::now();
        let before = self.session_keys_in_order();
        match result {
            Ok(d) => {
                let found: BTreeSet<SessionKey> = d.sessions.iter().map(|s| s.key.clone()).collect();
                for s in d.sessions {
                    if !self.deleted_during_refresh.contains(&s.key) {
                        self.note_waiting(&s);
                        self.sessions.insert(s.key.clone(), s);
                    }
                }
                let missing: Vec<SessionKey> = self
                    .sessions
                    .keys()
                    .filter(|k| k.provider == provider && !found.contains(k))
                    .cloned()
                    .collect();
                for k in missing {
                    // Created after this listing was asked for, so its absence
                    // says nothing. The next refresh decides.
                    if self.is_newer_than_refresh(&k) {
                        continue;
                    }
                    if d.complete {
                        self.sessions.remove(&k);
                        self.waiting.remove(&k);
                    } else if let Some(s) = self.sessions.get_mut(&k) {
                        s.runtime.mark_stale("not in the latest discovery result");
                    }
                }
                self.provider_status.insert(
                    provider,
                    ProviderStatus {
                        ok: true,
                        note: d.scope_note,
                        at: now,
                    },
                );
            }
            Err(e) => {
                // A fetch failure is not the session's error: keep rows, mark stale.
                for s in self.sessions.values_mut().filter(|s| s.key.provider == provider) {
                    s.runtime.mark_stale(format!("discovery failed: {e}"));
                }
                self.provider_status.insert(
                    provider,
                    ProviderStatus {
                        ok: false,
                        note: e.to_string(),
                        at: now,
                    },
                );
            }
        }
        self.ensure_selection_near(&before);
    }

    /// Apply a timer's `observe` of `keys`. Rows only change state: the set
    /// of sessions is discovery's to change. A row the answer leaves out is
    /// no longer seen running, so one that was goes back to Unknown rather
    /// than keep a state nobody reports. A failed observation marks the rows
    /// it asserted something about stale, as a failed listing does.
    pub fn apply_observed(
        &mut self,
        keys: Vec<SessionKey>,
        result: Result<Vec<RuntimeUpdate>, AdapterError>,
    ) {
        let now = Utc::now();
        let before = self.session_keys_in_order();
        match result {
            Ok(updates) => {
                let mut by_key: BTreeMap<SessionKey, Runtime> =
                    updates.into_iter().map(|u| (u.key, u.runtime)).collect();
                for key in keys {
                    if self.deleted_during_refresh.contains(&key) {
                        continue;
                    }
                    let Some(s) = self.sessions.get_mut(&key) else {
                        continue;
                    };
                    match by_key.remove(&key) {
                        Some(runtime) => s.runtime = runtime,
                        None if s.runtime.state != RuntimeState::Unknown => {
                            s.runtime = Runtime::observed(
                                RuntimeState::Unknown,
                                format!("no longer reported running by {}", key.provider.label()),
                                now,
                            );
                        }
                        None => continue,
                    }
                    let s = s.clone();
                    self.note_waiting(&s);
                }
            }
            Err(e) => {
                for key in keys {
                    if let Some(s) = self.sessions.get_mut(&key)
                        && s.runtime.state != RuntimeState::Unknown
                    {
                        s.runtime.mark_stale(format!("observe failed: {e}"));
                    }
                }
            }
        }
        self.ensure_selection_near(&before);
    }

    /// Record whether `s` waits on the user, and whether that is new. An
    /// unknown state says neither, so it leaves the record as it was.
    fn note_waiting(&mut self, s: &Session) {
        let now = match s.runtime.state {
            RuntimeState::Unknown => return,
            RuntimeState::WaitingApproval | RuntimeState::WaitingInput => true,
            _ => false,
        };
        let hidden = self.metas.get(&s.key).is_some_and(|m| m.is_hidden());
        if self.waiting.insert(s.key.clone(), now) == Some(false) && now && !hidden {
            self.started_waiting.push(s.key.clone());
        }
    }

    /// A request went back to its session while nobody was looking, so the
    /// next listing saying it waits is news again.
    fn asked_again(&mut self, key: &SessionKey) {
        self.waiting.insert(key.clone(), false);
    }

    /// Hold `p` for `time` more, within `APPROVAL_HOLD_MAX` of its asking.
    fn hold_for(p: &mut Pending, time: Duration) {
        p.give_back_at = Some((Instant::now() + time).min(p.asked + APPROVAL_HOLD_MAX));
    }

    /// The user is about to work in this session, so its next wait is theirs
    /// to see, not news.
    pub fn forget_waiting(&mut self, key: &SessionKey) {
        self.waiting.remove(key);
    }

    /// What to tell the terminal about sessions that started waiting on the
    /// user, if any did: the session's title, or how many.
    fn waiting_notice(&mut self) -> Option<String> {
        let keys = std::mem::take(&mut self.started_waiting);
        match keys.as_slice() {
            [] => None,
            [key] => {
                let title = self.view_of(key).map(|v| v.title().0)?;
                Some(format!(
                    "agnt: {} needs you",
                    crate::model::text::truncate_to_width(&crate::model::text::sanitize(&title), 60)
                ))
            }
            more => Some(format!("agnt: {} sessions need you", more.len())),
        }
    }

    fn is_newer_than_refresh(&self, key: &SessionKey) -> bool {
        match (
            self.refresh_started_at,
            self.sessions.get(key).and_then(|s| s.runtime.observed_at),
        ) {
            (Some(asked), Some(observed)) => observed > asked,
            _ => false,
        }
    }

    /// Record a background start. An interactive start has no identity yet, so
    /// it is handled by the event loop instead and never reaches this.
    pub fn apply_started(
        &mut self,
        provider: Provider,
        cwd: PathBuf,
        result: Result<StartOutcome, AdapterError>,
    ) {
        match result {
            Ok(StartOutcome::Started(res)) => {
                let mut s = Session::new(res.key.clone(), cwd);
                s.origin = Origin::Managed;
                s.runtime = Runtime::observed(RuntimeState::Starting, "start requested", Utc::now());
                s.runtime.handle = res.handle;
                s.last_activity_at = Some(Utc::now());
                self.selected = Some(res.key.clone());
                self.sessions.insert(res.key, s);
                self.mode = Mode::Normal;
            }
            // The event loop runs the plan; there is no row to add until the
            // conversation exists and discovery finds it.
            Ok(StartOutcome::Interactive(_)) => {}
            Err(e) => {
                self.mode = Mode::Message(format!("{}: cannot start: {e}", provider.label()));
            }
        }
        self.ensure_selection();
    }

    // ----- working directories ----------------------------------------

    /// Directories of live, listed sessions to read with git now.
    pub fn workspaces_due(&mut self, now: std::time::Instant) -> Vec<PathBuf> {
        let live: Vec<PathBuf> = self.live_dirs().cloned().collect();
        self.workspaces.due(live, now)
    }

    /// Pull request lookups to make now: for live, listed sessions whose
    /// directory git last saw on a branch.
    pub fn prs_due(&mut self, now: std::time::Instant) -> Vec<inferred::Lookup> {
        let live: Vec<inferred::Live> = self
            .sessions
            .values()
            .filter(|s| self.is_live_listed(s))
            .map(|s| inferred::Live {
                key: s.key.clone(),
                cwd: s.cwd.clone(),
                branch: self.workspaces.get(&s.cwd).and_then(|w| w.branch.clone()),
            })
            .collect();
        self.inferred.due(live, self.gh, now)
    }

    fn live_dirs(&self) -> impl Iterator<Item = &PathBuf> {
        self.sessions
            .values()
            .filter(|s| self.is_live_listed(s))
            .map(|s| &s.cwd)
    }

    /// Live work on the list, in a directory git can be asked about.
    fn is_live_listed(&self, s: &Session) -> bool {
        let hidden = self.metas.get(&s.key).is_some_and(|m| m.is_hidden());
        !(s.is_history() || hidden) && s.cwd.is_absolute()
    }

    /// Claim the refresh slot. Returns false when a refresh is already in
    /// flight, in which case another is queued to run after it, so a request
    /// made mid-refresh is answered by a listing taken after the request.
    pub fn begin_refresh(&mut self) -> bool {
        if self.refreshing {
            self.refresh_queued = true;
            // Someone is waiting on the queued one: say so.
            self.refresh_quiet = false;
            return false;
        }
        self.refreshing = true;
        self.refresh_quiet = false;
        self.refresh_started_at = Some(Utc::now());
        true
    }

    /// Claim the refresh slot for the timer. Unlike [`Self::begin_refresh`],
    /// nothing is queued when a refresh is in flight: that one will do.
    pub fn begin_quiet_refresh(&mut self) -> bool {
        if self.refreshing {
            return false;
        }
        self.begin_refresh();
        self.refresh_quiet = true;
        true
    }

    /// Whether a refresh the user or an operation asked for is running. The
    /// timer's refreshes are not announced.
    pub fn refresh_announced(&self) -> bool {
        self.refreshing && !self.refresh_quiet
    }

    /// When the timer should refresh next, or `None` while a refresh is in
    /// flight. Often while a session is working or waiting, since that is
    /// when one can start waiting on the user; rarely otherwise (an idle
    /// session does not change by itself), to pick up sessions started
    /// outside agnt.
    pub fn next_auto_refresh(&self) -> Option<Instant> {
        if self.refreshing {
            return None;
        }
        // A failed listing marks rows unconfirmed. One that was working or
        // waiting until recently still counts, so a failed poll does not
        // slow the timer; a listing that keeps failing does, once the last
        // confirmation is older than UNCONFIRMED_STILL_ACTIVE.
        let recent = Utc::now() - UNCONFIRMED_STILL_ACTIVE;
        let active = self.sessions.values().any(|s| {
            let rt = &s.runtime;
            let state = match rt.state {
                RuntimeState::Unknown if rt.observed_at.is_some_and(|at| at > recent) => {
                    rt.last_known_state.unwrap_or(RuntimeState::Unknown)
                }
                state => state,
            };
            state.is_active() && !self.metas.get(&s.key).is_some_and(|m| m.is_hidden())
        });
        let interval = if active {
            AUTO_REFRESH_ACTIVE
        } else {
            AUTO_REFRESH_QUIET
        };
        Some(
            self.last_refresh_done
                .map_or_else(Instant::now, |done| done + interval),
        )
    }

    /// Whether a session agnt started has not been confirmed by its provider
    /// yet. While one has not, the list keeps asking.
    pub fn has_starting(&self) -> bool {
        self.sessions
            .values()
            .any(|s| s.runtime.state == RuntimeState::Starting)
    }

    /// The directory the next session starts in.
    pub fn new_session_cwd(&self) -> PathBuf {
        self.shell_cwd.clone()
    }

    // ----- shell mode ----------------------------------------------------

    /// Every key in shell mode belongs to the shell, except the one that
    /// leaves. Returning `None` means the key was not handled here, which
    /// only happens when there is no shell running yet.
    fn handle_shell_key(&mut self, key: KeyEvent) -> Option<Vec<Effect>> {
        let pty = self.pty.as_mut()?;
        if let Some(bytes) = shell::encode_key(key) {
            pty.send(&bytes);
        }
        Some(Vec::new())
    }

    /// Follow the shell into whatever directory it is sitting in, so a new
    /// session starts where the user navigated to. Read from the operating
    /// system, so it costs nothing at the prompt and works for any shell.
    pub fn sync_shell_cwd(&mut self) {
        if let Some(cwd) = self.pty.as_ref().and_then(PtyShell::cwd)
            && cwd.is_dir()
        {
            self.shell_cwd = cwd;
        }
    }

    /// Start the shell, or record why it could not start.
    pub fn open_shell(
        &mut self,
        program: &Path,
        rows: u16,
        cols: u16,
        on_output: impl Fn() + Send + 'static,
    ) {
        if self.pty.is_some() {
            return;
        }
        match PtyShell::spawn(program, &self.shell_cwd, rows.max(1), cols.max(1), on_output) {
            Ok(pty) => {
                self.pty = Some(pty);
                self.notice = None;
            }
            Err(e) => {
                self.notice = Some(format!("could not start {}: {e}", program.display()));
                self.input_mode = InputMode::Task;
            }
        }
    }

    /// How often the shell's directory is read while it is alive. Reading it
    /// costs a process on macOS, so it is not done on every keystroke.
    const CWD_POLL: std::time::Duration = std::time::Duration::from_millis(150);

    /// Follow the shell while it is running, not only when it is left.
    ///
    /// A shell that exits takes its directory with it — the kernel has
    /// nothing left to answer about a process that is gone — so the last
    /// directory has to have been observed before `exit`. Polling is
    /// therefore the only option, and it is not exact: `cd elsewhere && exit`
    /// on one line never exists long enough to be seen, and starts the next
    /// session where the shell was before it.
    pub fn poll_shell_cwd(&mut self) {
        // Only while the user is in the shell: it cannot move on its own, and
        // the shell now runs from launch, so polling outside shell mode would
        // be a process spawned every 150 ms for the life of the program.
        if self.pty.is_none() || self.input_mode != InputMode::Shell {
            return;
        }
        let now = std::time::Instant::now();
        if self.last_cwd_poll.is_some_and(|t| now - t < Self::CWD_POLL) {
            return;
        }
        self.last_cwd_poll = Some(now);
        self.sync_shell_cwd();
    }

    /// Tell the shell how big the text area is, so a resized window reflows
    /// the shell's own output rather than leaving it wrapped for the old
    /// width.
    pub fn fit_shell(&mut self, rows: u16, cols: u16) {
        if let Some(pty) = self.pty.as_mut() {
            pty.resize(rows, cols);
        }
    }

    /// Drop the shell when it has exited, so `exit` gives the text area back
    /// to the task prompt rather than leaving a dead screen in it.
    pub fn reap_shell(&mut self) {
        if self.pty.as_mut().is_some_and(PtyShell::has_exited) {
            // No sync here: the process is already gone, so there is nothing
            // left to ask. `poll_shell_cwd` is what kept up with it.
            self.pty = None;
            self.last_cwd_poll = None;
            self.input_mode = InputMode::Task;
        }
    }

    /// The selected session's key, when its short content has not been
    /// fetched yet. Returns it once per key so drawing never queues repeats.
    pub fn take_preview_request(&mut self) -> Option<SessionKey> {
        let key = self.selected.clone()?;
        let session = self.sessions.get(&key)?;
        if session.preview.is_some() || self.preview_requested.contains(&key) {
            return None;
        }
        self.preview_requested.insert(key.clone());
        Some(key)
    }

    /// Whether the user is reading back through this session's conversation.
    /// Its turns are left as they are until they return to the newest one, so
    /// the text does not move under them.
    fn reading_back(&self, key: &SessionKey) -> bool {
        self.selected.as_ref() == Some(key)
            && self
                .conversation_scroll
                .borrow()
                .as_ref()
                .is_some_and(|s| &s.key == key)
    }

    /// The selected session's key, once each time the selection changes to it.
    pub fn take_conversation_request(&mut self) -> Option<SessionKey> {
        let key = self.selected.clone()?;
        if self.reading_back(&key)
            || self.conversation_asked.as_ref() == Some(&key)
            || self.conversation_reading.as_ref() == Some(&key)
        {
            return None;
        }
        self.conversation_reading = Some(key.clone());
        self.conversation_asked = Some(key.clone());
        self.conversation_state = self.sessions.get(&key).map(|s| s.runtime.state);
        Some(key)
    }

    pub fn save_cache(&self) -> Result<(), crate::storage::StorageError> {
        let rows: Vec<Session> = self.sessions.values().cloned().collect();
        self.cache.save(&rows)
    }

    /// What quitting the list does to running sessions, for the quit dialog.
    pub fn quit_note(&self) -> String {
        let managed = self
            .sessions
            .values()
            .filter(|s| s.origin == Origin::Managed && s.runtime.state.is_live())
            .count();
        if managed == 0 {
            "No running session was started by agnt. Work inside each tool is unaffected.".to_string()
        } else {
            format!("agnt started {managed} running session(s). Quitting agnt does not stop them.")
        }
    }

    // ----- input ----------------------------------------------------------

    pub fn handle_event(&mut self, event: Event) -> Vec<Effect> {
        match event {
            Event::Key(key) if key.kind == KeyEventKind::Press => self.handle_key(key),
            Event::Paste(text) => {
                self.handle_paste(&text);
                Vec::new()
            }
            Event::Mouse(mouse) => {
                self.handle_mouse(mouse);
                Vec::new()
            }
            // The user turned to another terminal, perhaps the session's
            // own: its prompt goes back there.
            Event::FocusLost => {
                self.focused = false;
                self.release_approvals(Some(
                    "permission requests went back to their sessions, which ask them there",
                ));
                Vec::new()
            }
            Event::FocusGained => {
                self.focused = true;
                Vec::new()
            }
            // Nothing counts as shown until it is drawn at the new size.
            Event::Resize(..) => {
                self.screen = ratatui::layout::Rect::default();
                Vec::new()
            }
            _ => Vec::new(),
        }
    }

    /// A click selects the session under it. The wheel scrolls the
    /// conversation panel when over it, and moves the selection elsewhere.
    /// Only while the list is in front: a dialog keeps the mouse off the
    /// rows behind it.
    pub fn handle_mouse(&mut self, mouse: MouseEvent) {
        if self.mode != Mode::Normal {
            return;
        }
        let at = ratatui::layout::Position::new(mouse.column, mouse.row);
        let over_conversation = self.conversation_area.get().contains(at);
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                let hit = self
                    .list_hits
                    .borrow()
                    .iter()
                    .find(|h| h.area.contains(at))
                    .map(|h| h.key.clone());
                if let Some(key) = hit {
                    self.selected = Some(key);
                }
            }
            MouseEventKind::ScrollDown if over_conversation => self.scroll_conversation(false),
            MouseEventKind::ScrollUp if over_conversation => self.scroll_conversation(true),
            MouseEventKind::ScrollDown => self.move_selection(1),
            MouseEventKind::ScrollUp => self.move_selection(-1),
            _ => {}
        }
    }

    fn scroll_conversation(&mut self, older: bool) {
        let Some(key) = self.selected.clone() else {
            return;
        };
        let scroll = self.conversation_scroll.get_mut();
        let back = scroll.as_ref().filter(|s| s.key == key).map_or(0, |s| s.back);
        let back = if older {
            back.saturating_add(CONVERSATION_WHEEL_LINES)
        } else {
            back.saturating_sub(CONVERSATION_WHEEL_LINES)
        };
        *scroll = (back > 0).then_some(ConversationScroll { key, back });
    }

    /// Pasted text goes, whole, wherever typing would have gone. It is never
    /// read as keys, so a line break in it does not start a session.
    pub fn handle_paste(&mut self, text: &str) {
        // The search line holds one line, so it takes the paste as one.
        let one_line = || text.split(['\r', '\n']).collect::<Vec<_>>().join(" ");
        // A paste is typing: like a typed key, it closes the delete dialog.
        if matches!(self.mode, Mode::DeleteDialog { .. }) {
            self.mode = Mode::Normal;
        }
        match &mut self.mode {
            Mode::Normal => match self.input_mode {
                InputMode::Shell => {
                    if let Some(pty) = self.pty.as_mut() {
                        pty.paste(text);
                    }
                }
                InputMode::Task => self.draft.insert_str(text),
            },
            Mode::Search => {
                self.query.push_str(&one_line());
                self.ensure_selection();
            }
            _ => {}
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> Vec<Effect> {
        // A dropped open's note lasts until the next key.
        if self.opening.is_none() {
            self.opening_note = None;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl && key.code == KeyCode::Char('c') {
            return self.interrupt();
        }
        let mode = self.mode.clone();
        match mode {
            Mode::Normal => self.handle_normal(key),
            Mode::Shortcuts => {
                self.mode = Mode::Normal;
                Vec::new()
            }
            Mode::Search => {
                match key.code {
                    KeyCode::Esc => {
                        self.query.clear();
                        self.mode = Mode::Normal;
                    }
                    KeyCode::Enter => self.mode = Mode::Normal,
                    KeyCode::Backspace => {
                        self.query.pop();
                    }
                    KeyCode::Char('u') if ctrl => self.query.clear(),
                    KeyCode::Char(c) if !ctrl => self.query.push(c),
                    _ => {}
                }
                self.ensure_selection();
                Vec::new()
            }
            // Every dialog confirms with Enter and backs out with Esc. A second
            // choice, where there is one, is its first letter.
            Mode::DeleteDialog { key: target, .. } => match key.code {
                // Only a plain Enter confirms. Shift+Enter and Alt+Enter
                // break a line, so they are typing and fall through to the
                // prompt below; any other chord on Enter just backs out.
                KeyCode::Enter if key.modifiers.is_empty() => {
                    self.mode = Mode::Normal;
                    // Attaching to a session being removed helps nobody.
                    if self.opening.as_ref().is_some_and(|o| o.key == target) {
                        self.cancel_opening("the session is being deleted");
                    }
                    vec![Effect::Delete(target)]
                }
                KeyCode::Enter if !key.modifiers.intersects(KeyModifiers::SHIFT | KeyModifiers::ALT) => {
                    self.mode = Mode::Normal;
                    Vec::new()
                }
                KeyCode::Esc => {
                    self.mode = Mode::Normal;
                    Vec::new()
                }
                // More of the key that opened it, held a moment too long.
                KeyCode::Backspace | KeyCode::Delete => Vec::new(),
                // Any other key means the user is doing something else, most
                // likely typing the next task. Close the dialog and let the
                // key act as it would on the list, so nothing typed is lost
                // and the Enter that ends the task cannot confirm a delete.
                _ => {
                    self.mode = Mode::Normal;
                    self.handle_normal(key)
                }
            },
            Mode::ChooseAction { key: target } => match key.code {
                KeyCode::Enter => {
                    self.mode = Mode::Normal;
                    self.open(target, true)
                }
                KeyCode::Char('r') => {
                    self.mode = Mode::Normal;
                    self.open(target, false)
                }
                KeyCode::Esc => {
                    self.mode = Mode::Normal;
                    Vec::new()
                }
                _ => Vec::new(),
            },
            // Allowing runs something, so it has its own key: a held Enter,
            // which opened this, can only ever attach. Keys typed just
            // before the dialog appeared do not answer it, and a request
            // that did not fit on the screen cannot be allowed from here.
            Mode::Approval { id } => {
                let target = self.approval_by_id(id).map(|p| p.key.clone());
                let settled = self
                    .approval_opened
                    .is_none_or(|at| at.elapsed() >= APPROVAL_SETTLE);
                match key.code {
                    KeyCode::Char('y')
                        if !ctrl && settled && crate::ui::approval_fits(self, id, self.screen) =>
                    {
                        self.mode = Mode::Normal;
                        self.answer(id, Answer::Allow);
                        Vec::new()
                    }
                    KeyCode::Char('y') if !ctrl && settled => {
                        self.notice = Some(
                            "this request did not fit on screen: enter answers it in the session".into(),
                        );
                        Vec::new()
                    }
                    KeyCode::Char('n') if !ctrl && settled => {
                        self.mode = Mode::Normal;
                        self.answer(id, Answer::Deny);
                        Vec::new()
                    }
                    // The session shows its own prompt for this request: here
                    // once it gets the terminal, or where it runs when agnt
                    // cannot attach to it.
                    KeyCode::Enter => {
                        self.mode = Mode::Normal;
                        self.answer(id, Answer::Pass);
                        match target {
                            Some(key) if self.can_attach(key.provider) => self.open(key, true),
                            Some(key) => {
                                self.mode = Mode::Message(format!(
                                    "{} asks again in the terminal it runs in.",
                                    key.provider.label()
                                ));
                                Vec::new()
                            }
                            None => Vec::new(),
                        }
                    }
                    // Still unanswered: the session waits for it until it is
                    // answered or its hook gives up.
                    KeyCode::Esc => {
                        self.mode = Mode::Normal;
                        // Left for later: it waits as long again before it goes back.
                        if let Some(p) = self.approvals.iter_mut().find(|p| p.id == id) {
                            Self::hold_for(p, APPROVAL_UNOPENED);
                        }
                        self.notice = Some(format!(
                            "the session is still waiting; unless you open it, it gets the request back in {} s",
                            APPROVAL_UNOPENED.as_secs()
                        ));
                        Vec::new()
                    }
                    _ => Vec::new(),
                }
            }
            Mode::ReplyConfirm {
                key: target, text, ..
            } => match key.code {
                KeyCode::Enter | KeyCode::Char('y') => {
                    self.mode = Mode::Normal;
                    self.send_reply(target, text, true)
                }
                KeyCode::Esc | KeyCode::Char('n') => {
                    self.mode = Mode::Normal;
                    self.notice = Some("reply not sent; it is still in the prompt".into());
                    Vec::new()
                }
                _ => Vec::new(),
            },
            Mode::QuitConfirm => match key.code {
                KeyCode::Enter => {
                    self.should_quit = true;
                    vec![Effect::Quit]
                }
                KeyCode::Esc => {
                    self.mode = Mode::Normal;
                    Vec::new()
                }
                _ => Vec::new(),
            },
            Mode::Message(_) => {
                self.mode = Mode::Normal;
                Vec::new()
            }
        }
    }

    /// Ctrl+C. Like a shell's, it throws away what is being typed first, and
    /// only quits when there is nothing left to throw away. In shell mode it
    /// belongs to the shell, which is the only way to stop a command there.
    fn interrupt(&mut self) -> Vec<Effect> {
        match &mut self.mode {
            Mode::Normal if self.input_mode == InputMode::Shell && self.pty.is_some() => {
                if let Some(pty) = self.pty.as_mut() {
                    pty.send(&[3]);
                }
                return Vec::new();
            }
            Mode::Normal if !self.draft.buffer.is_empty() => {
                self.draft.clear();
                return Vec::new();
            }
            Mode::Search if !self.query.is_empty() => {
                self.query.clear();
                self.ensure_selection();
                return Vec::new();
            }
            _ => {}
        }
        self.should_quit = true;
        vec![Effect::Quit]
    }

    /// Keys while the list is in front.
    ///
    /// Printable characters go to the new-session prompt, so every action
    /// needs a modifier. The line-editing chords a text field owes its user —
    /// Ctrl+U and Ctrl+W — stay with the text; the rest are actions.
    fn handle_normal(&mut self, key: KeyEvent) -> Vec<Effect> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if !matches!(key.code, KeyCode::Backspace | KeyCode::Delete) {
            self.erase_run = None;
        }

        // Shift+Tab swaps agnt's prompt for the user's shell and back. The
        // task text stays where it was, so a trip through the shell to find
        // the right directory never costs a half-typed task.
        if key.code == KeyCode::BackTab {
            self.input_mode = match self.input_mode {
                InputMode::Task => InputMode::Shell,
                InputMode::Shell => InputMode::Task,
            };
            if self.input_mode == InputMode::Shell {
                // Keys now go to the shell; a hand-off mid-command would
                // send the rest of them to the agent.
                self.cancel_opening("you switched to the shell");
                // Starting a shell is expensive, so it waits until shell mode
                // is actually opened; after that the same one is kept, which
                // is what makes its history and its directory persist.
                if self.pty.is_none() {
                    return vec![Effect::StartShell];
                }
            } else {
                // Leaving: take the directory the user navigated to with them.
                self.sync_shell_cwd();
            }
            return Vec::new();
        }
        if self.input_mode == InputMode::Shell
            && let Some(effects) = self.handle_shell_key(key)
        {
            return effects;
        }

        match key.code {
            // Shift+Enter breaks the line. Terminals without the kitty
            // keyboard protocol send Shift+Enter as a plain Enter, so the
            // chords that survive legacy encoding — Alt+Enter and Ctrl+J —
            // do the same.
            KeyCode::Enter if key.modifiers.intersects(KeyModifiers::SHIFT | KeyModifiers::ALT) => {
                self.draft.insert('\n');
            }
            KeyCode::Char('j') if ctrl => self.draft.insert('\n'),

            // Enter acts on the prompt when it has something, and on the
            // selected row when it does not.
            KeyCode::Enter => {
                if !self.draft.buffer.trim().is_empty() {
                    let draft = self.draft.clone();
                    let effects = self.submit_new_session(&draft);
                    if !effects.is_empty() {
                        self.draft.clear();
                    }
                    return effects;
                }
                return self.open_selected();
            }
            KeyCode::Down => self.move_selection(1),
            KeyCode::Up => self.move_selection(-1),

            // The new session's agent.
            KeyCode::Tab => {
                self.draft.provider = match self.draft.provider {
                    Provider::Claude => Provider::Codex,
                    Provider::Codex => Provider::Claude,
                };
            }

            // Editing the prompt. Up and Down belong to the list, so only
            // the horizontal keys move the caret.
            KeyCode::Backspace | KeyCode::Delete if !self.draft.buffer.is_empty() => {
                if key.code == KeyCode::Backspace {
                    self.draft.backspace();
                } else {
                    self.draft.delete();
                }
                self.erase_run = Some(Instant::now());
            }
            // With nothing to edit, Delete acts on the selected row. Backspace
            // too: it is the key labelled "delete" on a Mac. Deleting is
            // permanent, so it only opens a dialog that Enter confirms, and
            // not while the key is still held from erasing the prompt.
            // The window outlasts the default repeat delay on common systems,
            // not the longest one a user can configure (about 1.8 s on macOS).
            // Typing closing the dialog is the second guard for that case.
            KeyCode::Delete | KeyCode::Backspace => {
                let now = Instant::now();
                if self
                    .erase_run
                    .is_some_and(|last| now.duration_since(last) < ERASE_SETTLE)
                {
                    self.erase_run = Some(now);
                } else if let Some(v) = self.selected_view() {
                    self.erase_run = None;
                    self.mode = Mode::DeleteDialog {
                        key: v.key().clone(),
                        live: v.state().is_live(),
                    };
                }
            }
            KeyCode::Left => self.draft.left(),
            KeyCode::Right => self.draft.right(),
            KeyCode::Home => self.draft.home(),
            KeyCode::Char('a') if ctrl => self.draft.home(),
            KeyCode::End => self.draft.end(),
            KeyCode::Char('e') if ctrl => self.draft.end(),
            KeyCode::Char('u') if ctrl => self.draft.clear(),
            KeyCode::Char('w') if ctrl => self.draft.delete_word(),
            KeyCode::Esc => {
                self.draft.clear();
                self.cancel_opening("cancelled");
            }

            // Actions.
            KeyCode::Char('t') if ctrl => {
                self.view = self.view.next();
                self.ensure_selection();
            }
            KeyCode::Char('f') if ctrl => self.mode = Mode::Search,
            KeyCode::Char('s') if ctrl => return self.reply_selected(),
            KeyCode::Char('r') if ctrl => {
                self.workspaces.expire();
                self.inferred.expire();
                return vec![Effect::Refresh];
            }
            // One switch for everything folded away: stopped sessions,
            // saved history and hidden rows.
            KeyCode::Char('o') if ctrl => {
                let on = !(self.show_history && self.show_hidden);
                self.show_history = on;
                self.show_hidden = on;
                self.ensure_selection();
            }

            // `?` is a shortcut only when it would otherwise start a sentence.
            KeyCode::Char('?') if self.draft.buffer.is_empty() => self.mode = Mode::Shortcuts,
            KeyCode::Char(c) if !ctrl => self.draft.insert(c),
            _ => {}
        }
        Vec::new()
    }

    /// Enter on a row: attach when it is running, resume when it has stopped,
    /// and ask when the state does not decide.
    fn open_selected(&mut self) -> Vec<Effect> {
        let Some(v) = self.selected_view() else {
            return Vec::new();
        };
        let k = v.session.key.clone();
        if let Some(id) = self.approval_for(&k).map(|p| p.id) {
            self.open_approval(id);
            return Vec::new();
        }
        match v.state() {
            s if s.is_live() => self.open(k, true),
            RuntimeState::Stopped => self.open(k, false),
            _ => {
                self.mode = Mode::ChooseAction { key: k };
                Vec::new()
            }
        }
    }

    /// Ctrl+S: send what the prompt holds to the selected session.
    fn reply_selected(&mut self) -> Vec<Effect> {
        let text = self.draft.buffer.trim().to_string();
        let Some(key) = self.selected.clone() else {
            self.notice = Some("select a session to reply to".into());
            return Vec::new();
        };
        if text.is_empty() {
            self.notice =
                Some("type a reply in the prompt, then ctrl+s sends it to the selected session".into());
            return Vec::new();
        }
        self.send_reply(key, text, false)
    }

    fn send_reply(&mut self, key: SessionKey, text: String, confirmed: bool) -> Vec<Effect> {
        if let Some(other) = &self.replying {
            self.notice = Some(format!("still replying to {}", self.session_name(other)));
            return Vec::new();
        }
        let cwd = self.session_cwd(&key);
        self.notice = Some(format!("replying to {}…", self.session_name(&key)));
        self.replying = Some(key.clone());
        vec![Effect::Reply {
            key,
            request: ReplyRequest { text, cwd, confirmed },
        }]
    }

    /// What came of a reply. Sent: the prompt is cleared if it still holds
    /// the text, and the session is read again. Anything else keeps the text.
    fn apply_replied(
        &mut self,
        key: SessionKey,
        text: String,
        result: Result<ReplyOutcome, AdapterError>,
    ) -> Vec<Effect> {
        if self.replying.as_ref() == Some(&key) {
            self.replying = None;
        }
        match result {
            Ok(ReplyOutcome::Sent { note }) => {
                if self.draft.buffer.trim() == text {
                    self.draft.clear();
                }
                self.notice = Some(format!("reply to {}: {note}", self.session_name(&key)));
                if self.selected.as_ref() == Some(&key) {
                    self.conversation_asked = None;
                }
                return vec![Effect::Refresh];
            }
            Ok(ReplyOutcome::Confirm { question }) if self.mode == Mode::Normal => {
                self.notice = None;
                self.mode = Mode::ReplyConfirm { key, text, question };
            }
            Ok(ReplyOutcome::Confirm { .. }) => {
                self.notice = Some("the reply needs your go-ahead first; press ctrl+s again".into());
            }
            Err(e) => {
                self.notice = None;
                self.mode = Mode::Message(format!("{}: reply not sent: {e}", key.provider.label()));
            }
        }
        Vec::new()
    }

    /// Turn the bar's contents into a start request. An empty task is refused
    /// here rather than sent to a provider that would reject it.
    fn submit_new_session(&mut self, draft: &NewSession) -> Vec<Effect> {
        let prompt = draft.buffer.trim().to_string();
        if prompt.is_empty() {
            self.mode = Mode::Message("Type what the session should do, then press Enter.".into());
            return Vec::new();
        }
        let cwd = self.new_session_cwd();
        if !cwd.is_dir() {
            self.mode = Mode::Message(format!("cwd does not exist: {}", cwd.display()));
            return Vec::new();
        }
        self.mode = Mode::Normal;
        vec![Effect::Start {
            provider: draft.provider,
            request: StartRequest {
                operation_id: new_operation_id(draft.provider),
                cwd,
                prompt: Some(prompt),
            },
        }]
    }

    /// Attach to `key`, or resume it, as an effect, claiming the one open
    /// slot here, where the key is pressed, so a later key in the same batch
    /// (Esc, a confirmed delete, the shell) can still cancel it. Nothing while
    /// another open is being prepared.
    fn open(&mut self, key: SessionKey, attach: bool) -> Vec<Effect> {
        if self.begin_opening(&key).is_none() {
            return Vec::new();
        }
        vec![if attach {
            Effect::Attach(key)
        } else {
            Effect::Resume(key)
        }]
    }

    /// The token of the open claimed for `key`, if it is still wanted.
    pub fn open_token(&self, key: &SessionKey) -> Option<u64> {
        self.opening.as_ref().filter(|o| &o.key == key).map(|o| o.token)
    }

    /// Claim the one attach-or-resume slot for `key`: the token its plan
    /// must come back with. `None`, with a note, while another is being
    /// prepared.
    pub fn begin_opening(&mut self, key: &SessionKey) -> Option<u64> {
        if let Some(other) = &self.opening {
            self.opening_note = Some(format!("still opening {}", other.key.qualified()));
            return None;
        }
        self.open_tokens += 1;
        let token = self.open_tokens;
        self.opening = Some(Opening {
            token,
            key: key.clone(),
        });
        self.opening_note = Some(format!("opening {}", key.qualified()));
        Some(token)
    }

    /// Give up the open being prepared, saying why in the footer. Its plan
    /// is dropped when it arrives.
    pub fn cancel_opening(&mut self, why: &str) {
        if self.opening.take().is_some() {
            self.opening_note = Some(format!("not opened: {why}"));
        }
    }

    /// Why a plan with `token` for `key` is no longer wanted, if it is not:
    /// the user moved on, a dialog is open, or the row is gone. A plan is
    /// a check made earlier, so handing over after any of these would act
    /// on what nobody asked for now.
    fn stale_plan(&self, token: u64, key: &SessionKey) -> Option<&'static str> {
        if self
            .opening
            .as_ref()
            .is_none_or(|o| o.token != token || &o.key != key)
        {
            Some("you moved on")
        } else if self.mode != Mode::Normal {
            Some("a dialog is open")
        } else if self.input_mode == InputMode::Shell {
            Some("you switched to the shell")
        } else if !self.sessions.contains_key(key) {
            Some("the session is gone")
        } else {
            None
        }
    }

    /// Right before the hand-off: true when the plan is still the one
    /// wanted, which ends the open. Otherwise the plan is dropped, and the
    /// open ends too if it was this one.
    pub fn claim_hand_over(&mut self, token: u64, key: &SessionKey) -> bool {
        match self.stale_plan(token, key) {
            None => {
                self.opening = None;
                self.opening_note = None;
                true
            }
            Some(why) => {
                if self.opening.as_ref().is_some_and(|o| o.token == token) {
                    self.cancel_opening(why);
                }
                false
            }
        }
    }

    /// What the footer shows: an open in progress or dropped, else the
    /// standing notice.
    pub fn footer_notice(&self) -> Option<&str> {
        self.opening_note.as_deref().or(self.notice.as_deref())
    }

    /// Apply an event and return any work it asks the event loop to do.
    /// A provider that starts interactively needs the terminal, which only the
    /// loop owns, so that comes back as an effect rather than being applied.
    pub fn absorb(&mut self, event: AppEvent) -> Vec<Effect> {
        if let AppEvent::Started {
            result: Ok(StartOutcome::Interactive(plan)),
            ..
        } = &event
        {
            let plan = plan.clone();
            self.mode = Mode::Normal;
            // The new session takes the terminal: an open asked for before
            // it must not follow it once it exits.
            self.cancel_opening("a new session took the terminal");
            return vec![Effect::RunPlan(Box::new(plan))];
        }
        if let AppEvent::Replied { key, text, result } = event {
            return self.apply_replied(key, text, result);
        }
        if let AppEvent::Planned { key, token, result } = event {
            return match result {
                Ok(plan) if self.stale_plan(token, &key).is_none() => {
                    vec![Effect::HandOver {
                        token,
                        key,
                        plan: Box::new(plan),
                    }]
                }
                Ok(_) => {
                    self.claim_hand_over(token, &key);
                    Vec::new()
                }
                Err(e) => {
                    match self.stale_plan(token, &key) {
                        None => {
                            self.opening = None;
                            self.opening_note = None;
                            self.mode = Mode::Message(e.to_string());
                        }
                        Some(_) if self.opening.as_ref().is_some_and(|o| o.token == token) => {
                            self.cancel_opening(&e.to_string());
                        }
                        Some(_) => {}
                    }
                    Vec::new()
                }
            };
        }
        // A background start only says the session was asked for; its state
        // comes from the provider, so ask straight away.
        let started = matches!(
            event,
            AppEvent::Started {
                result: Ok(StartOutcome::Started(_)),
                ..
            }
        );
        let done = matches!(event, AppEvent::RefreshDone);
        let read = matches!(event, AppEvent::WorkspaceRead { .. });
        let mut effects = Vec::new();
        if let AppEvent::Approval(approval::Event::Asked(p)) = event {
            // A request is the moment the user is needed, whatever the
            // listing says, so it is news even for a session already
            // waiting. The notice names the tool and not what it would run:
            // desktop notifications are seen, and kept, beyond the terminal.
            let key = p.key.clone();
            let tool = p.description.tool.clone();
            if self.take_approval(p)
                && let Some(v) = self.view_of(&key)
            {
                effects.push(Effect::Notify(format!(
                    "agnt: {} asks to use {}",
                    crate::model::text::truncate_to_width(&v.title().0, 40),
                    crate::model::text::truncate_to_width(&tool, 30)
                )));
            }
            return effects;
        }
        self.handle_app_event(event);
        if started || (done && std::mem::take(&mut self.refresh_queued)) {
            effects.push(Effect::Refresh);
        }
        // Each listing also reads the directories of live sessions that are
        // due, so the count keeps the list's own pace.
        if done {
            let due = self.workspaces_due(std::time::Instant::now());
            if !due.is_empty() {
                effects.push(Effect::ReadWorkspaces(due));
            }
        }
        // A branch is known once its directory has been read, so a lookup
        // can follow the read rather than wait for the next listing.
        if done || read {
            let due = self.prs_due(std::time::Instant::now());
            if !due.is_empty() {
                effects.push(Effect::LookUpPrs(due));
            }
        }
        effects.extend(self.waiting_notice().map(Effect::Notify));
        effects
    }

    pub fn handle_app_event(&mut self, event: AppEvent) {
        match event {
            AppEvent::Discovered { provider, result } => {
                self.apply_discovery(provider, result);
                // The cache only has to be close enough to draw the next
                // start from; the timer's refreshes need not fsync it, and
                // quitting saves it anyway.
                if !self.refresh_quiet {
                    let _ = self.save_cache();
                }
            }
            AppEvent::Observed { keys, result } => self.apply_observed(keys, result),
            // `absorb` takes these, since a plan becomes a hand-off effect.
            AppEvent::Planned { .. } => {}
            AppEvent::RefreshDone => {
                let announced = !self.refresh_quiet;
                // Asked for by the user or on return from an attached CLI:
                // they want the newest turn, not where they had scrolled to.
                if announced {
                    *self.conversation_scroll.get_mut() = None;
                }
                self.deleted_during_refresh.clear();
                self.refreshing = false;
                self.refresh_quiet = false;
                self.refresh_started_at = None;
                self.last_refresh_done = Some(Instant::now());
                // Read the selected conversation again when it may have
                // grown: the session is working, its state changed since the
                // last read (the turn written on finishing or on starting to
                // wait), or the user or an operation asked for this refresh,
                // as on return from an attached CLI. A timer refresh leaves a
                // waiting or idle session's file alone.
                if self.selected_view().is_some_and(|v| {
                    announced
                        || matches!(v.state(), RuntimeState::Starting | RuntimeState::Running)
                        || Some(v.state()) != self.conversation_state
                }) {
                    self.conversation_asked = None;
                }
            }
            AppEvent::Previewed { key, result } => {
                // A failed or unsupported preview leaves the row alone; the
                // detail pane keeps saying the content was not fetched.
                if let Ok(Some(text)) = result
                    && let Some(s) = self.sessions.get_mut(&key)
                {
                    s.preview = Some(text);
                }
            }
            AppEvent::Conversed { key, result } => {
                if self.conversation_reading.as_ref() == Some(&key) {
                    self.conversation_reading = None;
                }
                match result {
                    // Read before the user scrolled back: read it again once
                    // they return to the newest turn.
                    Ok(_) if self.reading_back(&key) => self.conversation_asked = None,
                    Ok(turns) => {
                        self.conversations.insert(key, turns);
                    }
                    // A failed read leaves the panel empty, as for a missing file,
                    // but a failed re-read keeps the turns already shown.
                    Err(_) => {
                        self.conversations.entry(key).or_default();
                    }
                }
            }
            AppEvent::Started {
                provider,
                cwd,
                result,
            } => self.apply_started(provider, cwd, result),
            AppEvent::Deleted { key, result } => self.apply_deleted(key, result),
            // `absorb` takes these, since a sent reply asks for a refresh.
            AppEvent::Replied { .. } => {}
            // The shell drew; the next frame picks the screen up.
            AppEvent::ShellDrew => {}
            AppEvent::WorkspaceRead { cwd, git, took } => self.workspaces.apply_read(&cwd, git, took),
            AppEvent::PrsLooked { key, branch, result } => self.inferred.apply(&key, &branch, result),
            // `absorb` takes these, so it can say so.
            AppEvent::Approval(approval::Event::Asked(p)) => {
                self.take_approval(p);
            }
            AppEvent::Approval(approval::Event::Withdrawn(id)) => self.withdraw_approval(id),
        }
    }
}

pub fn expand_home(path: &str) -> PathBuf {
    if let Some(rest) = path.strip_prefix("~/")
        && let Some(home) = std::env::var_os("HOME")
    {
        return PathBuf::from(home).join(rest);
    }
    if path == "~"
        && let Some(home) = std::env::var_os("HOME")
    {
        return PathBuf::from(home);
    }
    PathBuf::from(path)
}

/// Unique per launch attempt so a timeout can be reconciled rather than retried.
pub fn new_operation_id(provider: Provider) -> String {
    format!(
        "{}-{}-{}",
        provider,
        Utc::now().format("%Y%m%dT%H%M%S%.6f"),
        std::process::id()
    )
}

// ----- event loop ---------------------------------------------------------

fn adapter_for(adapters: &[Arc<dyn Adapter>], provider: Provider) -> Option<Arc<dyn Adapter>> {
    adapters.iter().find(|a| a.provider() == provider).cloned()
}

/// Run one adapter call off the UI thread and send back the event it makes.
fn spawn_adapter_call<Fut>(
    adapters: &[Arc<dyn Adapter>],
    provider: Provider,
    tx: &mpsc::Sender<AppEvent>,
    call: impl FnOnce(Arc<dyn Adapter>) -> Fut,
) where
    Fut: std::future::Future<Output = AppEvent> + Send + 'static,
{
    let Some(adapter) = adapter_for(adapters, provider) else {
        return;
    };
    let tx = tx.clone();
    let event = call(adapter);
    tokio::spawn(async move {
        let _ = tx.send(event.await).await;
    });
}

/// Ring the terminal's bell, which a terminal or tmux turns into a badge, a
/// sound, or a bounce, and ask it for a desktop notification with OSC 9,
/// which terminals that do not know it ignore. `AGNT_NOTIFY=off` turns both
/// off.
fn notify(text: &str) {
    use std::io::Write;
    static OFF: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if *OFF.get_or_init(|| std::env::var("AGNT_NOTIFY").is_ok_and(|v| v == "off")) {
        return;
    }
    let mut out = std::io::stdout().lock();
    let _ = out.write_all(notice_sequence(text).as_bytes());
    let _ = out.flush();
}

/// OSC 9 with `text`, ended by a BEL, then a BEL that rings. Control
/// characters are dropped here, where the bytes are written, so no text can
/// end the sequence early or start another.
fn notice_sequence(text: &str) -> String {
    format!("\x1b]9;{}\x07\x07", crate::model::text::sanitize(text))
}

/// Ask each provider for its sessions. Discovery carries every session's
/// runtime state, so a refresh does not also call `observe`: for Claude that
/// ran `claude agents --json` twice more, for the same answer. Codex's
/// discovery asks its daemon itself.
fn spawn_refresh(app: &mut App, adapters: &[Arc<dyn Adapter>], tx: mpsc::Sender<AppEvent>) {
    if app.begin_refresh() {
        spawn_polls(adapters.iter().cloned().map(Poll::Discover).collect(), tx);
    }
}

/// One provider's part of a refresh.
enum Poll {
    Discover(Arc<dyn Adapter>),
    Observe(Arc<dyn Adapter>, Vec<SessionKey>),
}

fn spawn_polls(polls: Vec<Poll>, tx: mpsc::Sender<AppEvent>) {
    tokio::spawn(async move {
        let mut set = JoinSet::new();
        for poll in polls {
            let tx = tx.clone();
            set.spawn(async move {
                let event = match poll {
                    Poll::Discover(adapter) => AppEvent::Discovered {
                        provider: adapter.provider(),
                        result: adapter.discover().await,
                    },
                    Poll::Observe(adapter, keys) => {
                        let result = adapter.observe(&keys).await;
                        AppEvent::Observed { keys, result }
                    }
                };
                let _ = tx.send(event).await;
            });
        }
        while set.join_next().await.is_some() {}
        let _ = tx.send(AppEvent::RefreshDone).await;
    });
}

/// The timer's refresh: only the providers that can see a session's state
/// change, and without announcing itself. A provider whose discovery only
/// rereads history is observed instead, for the rows already listed.
fn spawn_auto_refresh(app: &mut App, adapters: &[Arc<dyn Adapter>], tx: mpsc::Sender<AppEvent>) {
    if adapters.is_empty() || !app.begin_quiet_refresh() {
        return;
    }
    let polls = adapters
        .iter()
        .cloned()
        .map(|adapter| {
            if adapter.polls_by_observe() {
                let provider = adapter.provider();
                let keys = app
                    .sessions
                    .keys()
                    .filter(|k| k.provider == provider)
                    .cloned()
                    .collect();
                Poll::Observe(adapter, keys)
            } else {
                Poll::Discover(adapter)
            }
        })
        .collect();
    spawn_polls(polls, tx);
}

/// Give the terminal to `plan` and take it back. Nobody sees the list
/// meanwhile, so every permission request goes back to its own session's
/// prompt, and new ones are passed at once, until the list is back; then the
/// user is in front of it again, whatever focus did meanwhile.
async fn hand_over(
    app: &mut App,
    guard: &mut terminal::TerminalGuard,
    gate: &terminal::InputGate,
    plan: &crate::providers::AttachPlan,
    approvals_open: &tokio::sync::watch::Sender<bool>,
) -> std::io::Result<std::process::ExitStatus> {
    approvals_open.send_replace(false);
    app.release_approvals(None);
    let status = terminal::handoff(guard, gate, plan).await;
    app.focused = true;
    approvals_open.send_replace(true);
    status
}

/// Listen for the sessions' permission hooks, and pass what they ask to the
/// event loop. The returned file is the socket, removed when it is dropped.
/// Another list already listening keeps the requests; this one says so in
/// the footer, as it does a socket that cannot be made.
async fn listen_for_approvals(
    app: &mut App,
    paths: &Paths,
    tx: mpsc::Sender<AppEvent>,
    open: tokio::sync::watch::Receiver<bool>,
) -> Option<approval::SocketFile> {
    let note = match approval::Listener::bind(&approval::socket_path(paths)).await {
        Ok(Some(listener)) => return Some(listener.serve(tx, AppEvent::Approval, open)),
        Ok(None) => "another agnt list is answering permission requests".to_string(),
        Err(e) => format!("permission requests cannot reach this list: {e}"),
    };
    app.notice = Some(note);
    None
}

/// Whether tmux, when agnt runs in it, passes focus changes on. It does not
/// unless `focus-events` is on, its default being off. Outside tmux, or
/// when tmux cannot be asked, the terminal's own reports are trusted.
async fn tmux_reports_focus() -> bool {
    if std::env::var_os("TMUX").is_none() {
        return true;
    }
    let asked = tokio::process::Command::new("tmux")
        .args(["show-options", "-gv", "focus-events"])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output();
    match tokio::time::timeout(Duration::from_secs(1), asked).await {
        Ok(Ok(out)) if out.status.success() => String::from_utf8_lossy(&out.stdout).trim() != "off",
        _ => true,
    }
}

/// Start the embedded shell, sized to the text area it will be drawn in.
///
/// Errors land in the app as a notice rather than being returned: a shell
/// that will not start is worth saying so about, and is not a reason for the
/// list to fail.
fn start_shell(
    app: &mut App,
    guard: &mut TerminalGuard,
    ev_tx: &mpsc::Sender<AppEvent>,
) -> anyhow::Result<()> {
    let tx = ev_tx.clone();
    let (rows, cols) = ui::shell_area_size(guard.terminal().size()?.into());
    app.open_shell(&shell::program(), rows, cols, move || {
        // A blocking send would deadlock the reader thread against a full
        // channel; a dropped redraw is harmless, because the next one carries
        // the screen.
        let _ = tx.try_send(AppEvent::ShellDrew);
    });
    Ok(())
}

/// How often the timer refreshes while some session is working or waiting,
/// and while none is. Such a session can start waiting on the user at any
/// moment; otherwise the list only changes when something is started
/// elsewhere.
const AUTO_REFRESH_ACTIVE: Duration = Duration::from_secs(5);
const AUTO_REFRESH_QUIET: Duration = Duration::from_secs(30);
/// How long a row a failed listing left unconfirmed keeps the timer at the
/// active interval.
const UNCONFIRMED_STILL_ACTIVE: chrono::TimeDelta = chrono::TimeDelta::seconds(60);

/// How often the list asks again while a session it started is unconfirmed.
const STARTING_POLL: std::time::Duration = std::time::Duration::from_secs(2);

/// Run the interactive list until the user quits.
pub async fn run_tui(paths: Paths, adapters: Vec<Arc<dyn Adapter>>) -> anyhow::Result<()> {
    let mut app = App::load(&paths);
    let (ev_tx, mut ev_rx) = mpsc::channel::<AppEvent>(64);
    let (in_tx, mut in_rx) = mpsc::channel::<Event>(64);
    let gate = Arc::new(InputGate::default());

    let mut guard = TerminalGuard::enter()?;
    let _reader = terminal::spawn_input_reader(gate.clone(), in_tx);
    spawn_refresh(&mut app, &adapters, ev_tx.clone());

    // Start the shell now rather than when Shift+Tab is first pressed. How
    // long a shell takes to start is its own configuration and not something
    // agnt can make faster — a `direnv` hook that sources a nix dev shell
    // costs seconds, in a terminal as much as here — so the wait is moved to
    // where the user is reading the list instead of to where they are waiting
    // for a prompt. Nothing blocks on it: the reader thread does the waiting.
    start_shell(&mut app, &mut guard, &ev_tx)?;

    // Permission requests from the sessions' hooks. Open while the list is
    // on screen; closed, so every request goes back to its tool, while the
    // terminal is handed to a session.
    let (approvals_open, open_rx) = tokio::sync::watch::channel(true);
    let _socket = listen_for_approvals(&mut app, &paths, ev_tx.clone(), open_rx.clone()).await;
    if !tmux_reports_focus().await {
        app.without_focus_reports();
        approvals_open.send_replace(app.takes_requests());
    }

    // A started session can take a moment to show up in its provider's
    // listing; until it does, keep asking rather than leave it at Starting.
    let mut starting_poll = tokio::time::interval(STARTING_POLL);
    starting_poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    // Without a timer the list only changed on Ctrl+R, so a session that
    // started waiting on the user stayed out of "needs you". Only providers
    // that can observe state are polled. Codex is polled through its daemon
    // alone: its saved history is what a timer would rescan for nothing.
    let mut polled = Vec::new();
    for adapter in &adapters {
        let caps = adapter.capabilities().await;
        if caps.observe.is_supported() {
            polled.push(adapter.clone());
        }
        // Enter on a permission request attaches only where the attached
        // session is known to show the request again. Codex sends it to the
        // client that owns the turn, which `codex resume` need not be, so a
        // Codex request is answered in the terminal it runs in.
        if caps.attach.is_supported() && adapter.provider() != Provider::Codex {
            app.attachable.insert(adapter.provider());
        }
    }
    // The branch and uncommitted work shown on live rows, read after each
    // listing. A few directories at a time, so many never crowd the machine.
    let workspace_gate = Arc::new(tokio::sync::Semaphore::new(4));
    // Pull requests suggested from those branches, through `gh`. Each
    // lookup reaches the network, so two at a time at most.
    app.gh = crate::github::gh_lookup_binary().is_some();
    let pr_gate = Arc::new(tokio::sync::Semaphore::new(2));

    let mut effects: Vec<Effect> = Vec::new();
    loop {
        // Both of these are properties of the frame about to be drawn: the
        // text area is sized by the window, and a shell the user typed `exit`
        // into must not be drawn as if it were still there.
        app.poll_shell_cwd();
        app.reap_shell();
        // Also what a resize cleared: only what is drawn counts as shown.
        app.screen = guard.terminal().size()?.into();
        let (rows, cols) = ui::shell_area_size(app.screen);
        app.fit_shell(rows, cols);

        guard.terminal().draw(|f| ui::draw(f, &app))?;

        if let Some(key) = app.take_preview_request()
            && let Some(adapter) = adapter_for(&adapters, key.provider)
        {
            let tx = ev_tx.clone();
            tokio::spawn(async move {
                let result = adapter.preview(&key, SessionView::EXCERPT_CHARS * 4).await;
                let _ = tx.send(AppEvent::Previewed { key, result }).await;
            });
        }

        if let Some(key) = app.take_conversation_request()
            && let Some(adapter) = adapter_for(&adapters, key.provider)
        {
            let tx = ev_tx.clone();
            tokio::spawn(async move {
                let result = adapter.conversation(&key, CONVERSATION_TURNS).await;
                let _ = tx.send(AppEvent::Conversed { key, result }).await;
            });
        }

        // Recomputed each turn, so a session that starts working shortens the
        // wait at once. No timer at all when nothing can be polled.
        let auto_due = app.next_auto_refresh().filter(|_| !polled.is_empty());
        let give_back = app.next_give_back();

        tokio::select! {
            Some(ev) = in_rx.recv() => {
                effects.extend(app.handle_event(ev));
                while let Ok(ev) = in_rx.try_recv() {
                    effects.extend(app.handle_event(ev));
                }
                // Focus decides whether requests reach the list at all.
                approvals_open.send_if_modified(|open| std::mem::replace(open, app.takes_requests()) != *open);
            }
            Some(ev) = ev_rx.recv() => {
                effects.extend(app.absorb(ev));
                while let Ok(ev) = ev_rx.try_recv() {
                    effects.extend(app.absorb(ev));
                }
            }
            _ = starting_poll.tick(), if app.has_starting() && !app.refreshing => {
                effects.push(Effect::Refresh);
            }
            _ = tokio::time::sleep_until(auto_due.unwrap_or_else(Instant::now).into()), if auto_due.is_some() => {
                spawn_auto_refresh(&mut app, &polled, ev_tx.clone());
            }
            _ = tokio::time::sleep_until(give_back.unwrap_or_else(Instant::now).into()), if give_back.is_some() => {
                app.give_back_due();
            }
            else => break,
        }

        for effect in effects.drain(..) {
            match effect {
                Effect::Quit => app.should_quit = true,
                Effect::Refresh => spawn_refresh(&mut app, &adapters, ev_tx.clone()),
                Effect::ReadWorkspaces(dirs) => {
                    for cwd in dirs {
                        let tx = ev_tx.clone();
                        let gate = workspace_gate.clone();
                        tokio::spawn(async move {
                            let _permit = gate.acquire_owned().await;
                            let started = std::time::Instant::now();
                            let git = crate::git::observe(&cwd).await;
                            let took = started.elapsed();
                            let _ = tx.send(AppEvent::WorkspaceRead { cwd, git, took }).await;
                        });
                    }
                }
                Effect::LookUpPrs(lookups) => {
                    for inferred::Lookup { key, cwd, branch } in lookups {
                        let tx = ev_tx.clone();
                        let gate = pr_gate.clone();
                        tokio::spawn(async move {
                            let _permit = gate.acquire_owned().await;
                            let result = crate::github::pr_for_branch(&cwd, &branch).await;
                            let _ = tx.send(AppEvent::PrsLooked { key, branch, result }).await;
                        });
                    }
                }
                Effect::Notify(text) => notify(&text),
                // The effect decides between attach and resume. Re-deriving it
                // here from the row's state would ignore what the user picked
                // in the ChooseAction dialog.
                effect @ (Effect::Attach(_) | Effect::Resume(_)) => {
                    let (key, attaching) = match effect {
                        Effect::Attach(key) => (key, true),
                        Effect::Resume(key) => (key, false),
                        _ => unreachable!("outer pattern admits only these two"),
                    };
                    // The slot was claimed when the key was pressed; a later
                    // key in the same batch may have given it up already.
                    let Some(token) = app.open_token(&key) else {
                        continue;
                    };
                    if adapter_for(&adapters, key.provider).is_none() {
                        app.cancel_opening("no adapter");
                        app.mode = Mode::Message(format!("no adapter for {}", key.provider.label()));
                        continue;
                    }
                    app.forget_waiting(&key);
                    // Off the loop: attach may ask the provider first (Claude's
                    // listing, the Codex daemon), and the list keeps drawing
                    // meanwhile. The hand-off follows when the plan arrives.
                    let cwd = app.session_cwd(&key);
                    spawn_adapter_call(&adapters, key.provider, &ev_tx, move |a| async move {
                        let result = if attaching {
                            a.attach(&key).await
                        } else {
                            a.resume(&key, &cwd).await
                        };
                        AppEvent::Planned { key, token, result }
                    });
                }
                Effect::HandOver { token, key, plan } => {
                    // Checked again here, not only when the plan arrived: an
                    // effect before this one in the same batch may have
                    // taken the terminal or opened a dialog.
                    if !app.claim_hand_over(token, &key) {
                        continue;
                    }
                    if !plan.note.is_empty() {
                        app.mode = Mode::Message(plan.note.clone());
                    }
                    let status = hand_over(&mut app, &mut guard, &gate, &plan, &approvals_open).await;
                    app.mode = match status {
                        Ok(s) if s.success() => Mode::Message("Back in the list. Refreshing state.".into()),
                        Ok(s) => Mode::Message(format!(
                            "{} exited with {s}. Refreshing state.",
                            plan.program.display()
                        )),
                        Err(e) => Mode::Message(format!("could not run it: {e}")),
                    };
                    // The session may have changed or committed
                    // files meanwhile: read them all again.
                    app.workspaces.expire();
                    spawn_refresh(&mut app, &adapters, ev_tx.clone());
                }
                Effect::Delete(key) => {
                    spawn_adapter_call(&adapters, key.provider, &ev_tx, |a| async move {
                        let result = a.delete(&key).await;
                        AppEvent::Deleted { key, result }
                    });
                }
                Effect::Reply { key, request } => {
                    if adapter_for(&adapters, key.provider).is_none() {
                        app.replying = None;
                        app.notice = None;
                        app.mode = Mode::Message(format!("no adapter for {}", key.provider.label()));
                        continue;
                    }
                    spawn_adapter_call(&adapters, key.provider, &ev_tx, |a| async move {
                        let text = request.text.clone();
                        let result = a.reply(&key, request).await;
                        AppEvent::Replied { key, text, result }
                    });
                }
                Effect::RunPlan(plan) => {
                    app.cancel_opening("a new session took the terminal");
                    app.mode = Mode::Message(plan.note.clone());
                    let status = hand_over(&mut app, &mut guard, &gate, &plan, &approvals_open).await;
                    app.mode = match status {
                        Ok(s) if s.success() => Mode::Message("Back in the list. Refreshing.".into()),
                        Ok(s) => Mode::Message(format!("{} exited with {s}.", plan.program.display())),
                        Err(e) => Mode::Message(format!("could not run it: {e}")),
                    };
                    app.workspaces.expire();
                    spawn_refresh(&mut app, &adapters, ev_tx.clone());
                }
                Effect::StartShell => start_shell(&mut app, &mut guard, &ev_tx)?,
                Effect::Start {
                    provider,
                    request: req,
                } => {
                    let Some(adapter) = adapter_for(&adapters, provider) else {
                        continue;
                    };
                    let tx = ev_tx.clone();
                    let cwd = req.cwd.clone();
                    tokio::spawn(async move {
                        let result = adapter.start(req).await;
                        let _ = tx
                            .send(AppEvent::Started {
                                provider,
                                cwd,
                                result,
                            })
                            .await;
                    });
                }
            }
        }
        if app.should_quit {
            break;
        }
    }

    let saved = app.save_cache();
    drop(guard);
    saved?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::View;

    fn key(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE)
    }

    fn code(c: KeyCode) -> KeyEvent {
        KeyEvent::new(c, KeyModifiers::NONE)
    }

    fn ctrl(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
    }

    /// A session as discovery produces one. `Origin::Discovered` matters:
    /// a session the provider still lists is not history even when its state
    /// is Unknown, and the list folds on that distinction.
    fn session(provider: Provider, id: &str, state: RuntimeState) -> Session {
        let mut s = Session::new(SessionKey::new(provider, id), "/tmp/proj");
        s.runtime = Runtime::observed(state, "test", Utc::now());
        s.origin = Origin::Discovered;
        s
    }

    fn app_with(dir: &tempfile::TempDir, sessions: Vec<Session>) -> App {
        let paths = Paths::at(dir.path());
        CacheStore::new(&paths).save(&sessions).unwrap();
        let mut app = App::load(&paths);
        // As `run_tui` sets it: Enter on a Claude request attaches; a Codex
        // one is answered in the terminal it runs in.
        app.attachable.insert(Provider::Claude);
        app
    }

    fn discovery(sessions: Vec<Session>, complete: bool) -> Discovery {
        Discovery {
            sessions,
            scope_note: "test".into(),
            complete,
        }
    }

    fn observed(id: &str, state: RuntimeState) -> RuntimeUpdate {
        RuntimeUpdate {
            key: SessionKey::new(Provider::Codex, id),
            runtime: Runtime::observed(state, "codex daemon", Utc::now()),
        }
    }

    fn state_of(app: &App, id: &str) -> RuntimeState {
        app.sessions[&SessionKey::new(Provider::Codex, id)].runtime.state
    }

    /// The timer's observe of Codex changes state only, and a thread that
    /// leaves the daemon goes back to Unknown rather than keep its last state.
    #[test]
    fn an_observation_sets_state_and_clears_what_it_no_longer_reports() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with(
            &dir,
            vec![
                session(Provider::Codex, "a", RuntimeState::Unknown),
                session(Provider::Codex, "b", RuntimeState::Unknown),
            ],
        );
        let keys = || {
            vec![
                SessionKey::new(Provider::Codex, "a"),
                SessionKey::new(Provider::Codex, "b"),
            ]
        };

        app.apply_observed(keys(), Ok(vec![observed("a", RuntimeState::Running)]));
        assert_eq!(state_of(&app, "a"), RuntimeState::Running);
        assert_eq!(state_of(&app, "b"), RuntimeState::Unknown);

        // Starting to wait is news, as it is from a listing.
        app.apply_observed(keys(), Ok(vec![observed("a", RuntimeState::WaitingInput)]));
        assert_eq!(state_of(&app, "a"), RuntimeState::WaitingInput);
        assert_eq!(app.started_waiting, vec![SessionKey::new(Provider::Codex, "a")]);

        app.apply_observed(keys(), Ok(vec![]));
        assert_eq!(state_of(&app, "a"), RuntimeState::Unknown);
        assert_eq!(app.sessions.len(), 2, "observe never removes a row");

        // An update for a row the list does not have adds nothing.
        app.apply_observed(
            vec![SessionKey::new(Provider::Codex, "z")],
            Ok(vec![observed("z", RuntimeState::Idle)]),
        );
        assert_eq!(app.sessions.len(), 2);
    }

    fn replied(k: &SessionKey, text: &str, result: Result<ReplyOutcome, AdapterError>) -> AppEvent {
        AppEvent::Replied {
            key: k.clone(),
            text: text.into(),
            result,
        }
    }

    /// Ctrl+S sends the prompt's text to the selected row, once; a sent
    /// reply clears the prompt and refreshes, a refused one keeps the text.
    #[test]
    fn ctrl_s_replies_to_the_selected_session_with_the_prompt() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with(&dir, vec![session(Provider::Codex, "a", RuntimeState::Idle)]);
        let k = SessionKey::new(Provider::Codex, "a");
        app.selected = Some(k.clone());

        // Nothing typed: nothing sent, and the footer says how.
        assert!(app.handle_key(ctrl('s')).is_empty());
        assert!(app.footer_notice().unwrap().contains("type a reply"));

        for c in "run the tests".chars() {
            app.handle_key(key(c));
        }
        let effects = app.handle_key(ctrl('s'));
        assert!(
            matches!(&effects[..], [Effect::Reply { key, request }]
                if key == &k && request.text == "run the tests" && !request.confirmed
                    && request.cwd == std::path::Path::new("/tmp/proj")),
            "{effects:?}"
        );
        assert!(app.footer_notice().unwrap().contains("replying"));
        // A second press while it is on its way sends nothing.
        assert!(app.handle_key(ctrl('s')).is_empty());
        assert_eq!(app.draft.buffer, "run the tests", "kept until it is sent");

        let err = AdapterError::Unsupported {
            provider: Provider::Codex,
            operation: crate::model::Operation::Reply,
            reason: "answer its request first".into(),
        };
        assert!(app.absorb(replied(&k, "run the tests", Err(err))).is_empty());
        assert!(matches!(&app.mode, Mode::Message(m) if m.contains("answer its request first")));
        assert_eq!(
            app.draft.buffer, "run the tests",
            "a refused reply keeps the text"
        );

        app.mode = Mode::Normal;
        assert_eq!(app.handle_key(ctrl('s')).len(), 1);
        let sent = Ok(ReplyOutcome::Sent { note: "sent".into() });
        let effects = app.absorb(replied(&k, "run the tests", sent));
        assert!(matches!(&effects[..], [Effect::Refresh]), "{effects:?}");
        assert!(app.draft.buffer.is_empty());
        assert_eq!(app.take_conversation_request(), Some(k.clone()), "read again");
        let notice = app.footer_notice().unwrap();
        let title = app.view_of(&k).unwrap().title().0;
        assert!(
            notice.contains(&title) && !notice.contains(&k.qualified()),
            "{notice}"
        );
    }

    /// A reply that must stop the session first asks, and only Enter sends it.
    #[test]
    fn a_reply_that_stops_the_session_asks_first() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with(&dir, vec![session(Provider::Claude, "a", RuntimeState::Idle)]);
        let k = SessionKey::new(Provider::Claude, "a");
        app.selected = Some(k.clone());
        for c in "go on".chars() {
            app.handle_key(key(c));
        }
        app.handle_key(ctrl('s'));
        let ask = || {
            Ok(ReplyOutcome::Confirm {
                question: "Replying stops it".into(),
            })
        };
        app.absorb(replied(&k, "go on", ask()));
        assert!(matches!(&app.mode, Mode::ReplyConfirm { question, .. } if question.contains("stops it")));

        // Esc backs out and keeps the text.
        assert!(app.handle_key(code(KeyCode::Esc)).is_empty());
        assert_eq!(app.mode, Mode::Normal);
        assert_eq!(app.draft.buffer, "go on");

        app.handle_key(ctrl('s'));
        app.absorb(replied(&k, "go on", ask()));
        // Other keys do nothing; Enter sends it, confirmed.
        assert!(app.handle_key(key('x')).is_empty());
        let effects = app.handle_key(code(KeyCode::Enter));
        assert!(
            matches!(&effects[..], [Effect::Reply { request, .. }] if request.confirmed && request.text == "go on"),
            "{effects:?}"
        );
        assert_eq!(app.mode, Mode::Normal);
    }

    fn plan_for(id: &str) -> AttachPlan {
        AttachPlan {
            program: "/usr/bin/codex".into(),
            args: vec!["resume".into(), id.into()],
            cwd: None,
            note: "rejoining".into(),
        }
    }

    /// An app with Codex row "a" and an open of it begun, as Enter does.
    fn opening_a(dir: &tempfile::TempDir) -> (App, SessionKey, u64) {
        let mut app = app_with(dir, vec![session(Provider::Codex, "a", RuntimeState::Idle)]);
        let k = SessionKey::new(Provider::Codex, "a");
        let token = app.begin_opening(&k).unwrap();
        (app, k, token)
    }

    fn planned(k: &SessionKey, token: u64) -> AppEvent {
        AppEvent::Planned {
            key: k.clone(),
            token,
            result: Ok(plan_for(&k.native_session_id)),
        }
    }

    /// Whether the effects hand the terminal over, as the event loop would
    /// decide right before doing it.
    fn hands_over(app: &mut App, effects: &[Effect]) -> bool {
        effects.iter().any(|e| match e {
            Effect::HandOver { token, key, .. } => app.claim_hand_over(*token, key),
            _ => false,
        })
    }

    /// Attach and resume are asked off the event loop: the plan arrives as
    /// an event and only then becomes a hand-off, so a slow provider check
    /// never freezes the list. One is prepared at a time.
    #[test]
    fn a_plan_arrives_as_an_event_and_becomes_the_hand_off() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, k, token) = opening_a(&dir);
        assert!(
            app.begin_opening(&k).is_none(),
            "a second Enter does not open it twice"
        );

        let effects = app.absorb(planned(&k, token));
        assert!(matches!(effects.as_slice(), [Effect::HandOver { plan, .. }] if **plan == plan_for("a")));
        assert!(hands_over(&mut app, &effects));
        assert!(app.begin_opening(&k).is_some(), "the slot is free again");
    }

    #[test]
    fn a_refused_plan_says_why() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, k, token) = opening_a(&dir);
        let effects = app.absorb(AppEvent::Planned {
            key: k,
            token,
            result: Err(AdapterError::Timeout {
                command: "codex daemon connect".into(),
                timeout_ms: 3000,
            }),
        });
        assert!(effects.is_empty());
        assert!(matches!(&app.mode, Mode::Message(m) if m.contains("timed out")));
    }

    fn interactive_start() -> AppEvent {
        AppEvent::Started {
            provider: Provider::Codex,
            cwd: "/tmp".into(),
            result: Ok(StartOutcome::Interactive(plan_for("new"))),
        }
    }

    /// A plan is a check made earlier. Once a new session has had the
    /// terminal, handing over to the old plan on its exit would act on what
    /// nobody asked for, possibly running a thread twice.
    #[test]
    fn a_plan_arriving_after_a_new_session_took_the_terminal_is_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, k, token) = opening_a(&dir);
        assert!(matches!(
            app.absorb(interactive_start()).as_slice(),
            [Effect::RunPlan(_)]
        ));
        let effects = app.absorb(planned(&k, token));
        assert!(!hands_over(&mut app, &effects));
        assert!(app.footer_notice().unwrap().starts_with("not opened"));
    }

    /// Both in one batch, the plan first: the hand-off is checked again when
    /// it runs, after the new session had the terminal.
    #[test]
    fn a_plan_batched_before_a_new_session_is_dropped_when_its_turn_comes() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, k, token) = opening_a(&dir);
        let mut effects = app.absorb(planned(&k, token));
        effects.extend(app.absorb(interactive_start()));
        assert!(!hands_over(&mut app, &effects));
    }

    #[test]
    fn a_plan_arriving_while_a_dialog_is_open_is_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, k, token) = opening_a(&dir);
        app.mode = Mode::DeleteDialog {
            key: k.clone(),
            live: true,
        };
        let effects = app.absorb(planned(&k, token));
        assert!(!hands_over(&mut app, &effects));
        assert!(matches!(app.mode, Mode::DeleteDialog { .. }), "the dialog stays");
    }

    #[test]
    fn a_plan_arriving_after_esc_is_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, k, token) = opening_a(&dir);
        app.handle_key(code(KeyCode::Esc));
        let effects = app.absorb(planned(&k, token));
        assert!(!hands_over(&mut app, &effects));
    }

    #[test]
    fn a_plan_for_a_deleted_row_is_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, k, token) = opening_a(&dir);
        app.apply_deleted(k.clone(), Ok(()));
        let effects = app.absorb(planned(&k, token));
        assert!(!hands_over(&mut app, &effects));
    }

    /// Enter on a live row, as the user does it: the open is claimed by
    /// the key, and the effect asks the loop to fetch the plan.
    fn enter_on_a(dir: &tempfile::TempDir) -> (App, SessionKey, u64) {
        let mut app = app_with(dir, vec![session(Provider::Codex, "a", RuntimeState::Unknown)]);
        let k = SessionKey::new(Provider::Codex, "a");
        // The daemon reports it, so Enter attaches.
        app.apply_observed(vec![k.clone()], Ok(vec![observed("a", RuntimeState::Idle)]));
        app.selected = Some(k.clone());
        assert_eq!(
            app.handle_key(code(KeyCode::Enter)),
            vec![Effect::Attach(k.clone())]
        );
        let token = app.open_token(&k).expect("claimed by the key");
        (app, k, token)
    }

    #[test]
    fn the_normal_path_from_enter_still_hands_over() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, k, token) = enter_on_a(&dir);
        let effects = app.absorb(planned(&k, token));
        assert!(hands_over(&mut app, &effects));
    }

    /// Enter then Esc read in one batch: the loop sees the Attach effect
    /// only after Esc, and starts nothing.
    #[test]
    fn enter_then_esc_in_one_batch_starts_no_hand_off() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, k, _) = enter_on_a(&dir);
        app.handle_key(code(KeyCode::Esc));
        assert_eq!(
            app.open_token(&k),
            None,
            "the loop's effect arm finds nothing to fetch"
        );
    }

    /// Confirming the delete gives the open up at once, before `Deleted`
    /// comes back, so the user is never attached to a session being removed.
    #[test]
    fn a_plan_arriving_after_the_delete_is_confirmed_is_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, k, token) = enter_on_a(&dir);
        app.mode = Mode::DeleteDialog {
            key: k.clone(),
            live: true,
        };
        assert_eq!(
            app.handle_key(code(KeyCode::Enter)),
            vec![Effect::Delete(k.clone())]
        );
        let effects = app.absorb(planned(&k, token));
        assert!(!hands_over(&mut app, &effects));
        assert!(app.sessions.contains_key(&k), "Deleted has not come back yet");
    }

    /// In shell mode every key goes to the shell; a hand-off then would send
    /// the rest of a command to the agent.
    #[test]
    fn a_plan_arriving_after_switching_to_the_shell_is_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, k, token) = enter_on_a(&dir);
        app.handle_key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT));
        assert_eq!(app.input_mode, InputMode::Shell);
        let effects = app.absorb(planned(&k, token));
        assert!(!hands_over(&mut app, &effects));
        // Even if the open had survived, shell mode alone makes it stale.
        app.open_tokens += 1;
        app.opening = Some(Opening {
            token: app.open_tokens,
            key: k.clone(),
        });
        assert!(!app.claim_hand_over(app.open_tokens, &k));
    }

    /// "opening …" shows over a standing footer warning without replacing it.
    #[test]
    fn opening_does_not_erase_the_standing_notice() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with(&dir, vec![session(Provider::Codex, "a", RuntimeState::Idle)]);
        app.notice = Some("another agnt list is answering permission requests".into());
        let k = SessionKey::new(Provider::Codex, "a");
        let token = app.begin_opening(&k).unwrap();
        assert!(app.footer_notice().unwrap().starts_with("opening"));
        let effects = app.absorb(planned(&k, token));
        assert!(hands_over(&mut app, &effects));
        assert_eq!(
            app.footer_notice(),
            Some("another agnt list is answering permission requests")
        );
    }

    #[test]
    fn a_failed_observation_marks_asserted_rows_stale() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with(&dir, vec![session(Provider::Codex, "a", RuntimeState::Unknown)]);
        let keys = vec![SessionKey::new(Provider::Codex, "a")];
        app.apply_observed(keys.clone(), Ok(vec![observed("a", RuntimeState::Running)]));
        app.apply_observed(
            keys,
            Err(AdapterError::Timeout {
                command: "codex daemon thread/read".into(),
                timeout_ms: 5000,
            }),
        );
        let rt = &app.sessions[&SessionKey::new(Provider::Codex, "a")].runtime;
        assert_eq!(rt.state, RuntimeState::Unknown);
        assert_eq!(rt.last_known_state, Some(RuntimeState::Running));
    }

    /// A Codex row the daemon reports running opens with attach, like any
    /// live row; one it does not report still asks.
    #[test]
    fn enter_on_a_codex_row_the_daemon_reports_attaches() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with(&dir, vec![session(Provider::Codex, "a", RuntimeState::Unknown)]);
        let k = SessionKey::new(Provider::Codex, "a");
        app.apply_observed(vec![k.clone()], Ok(vec![observed("a", RuntimeState::Idle)]));
        app.selected = Some(k.clone());
        assert_eq!(
            app.handle_key(code(KeyCode::Enter)),
            vec![Effect::Attach(k.clone())]
        );

        app.apply_observed(vec![k.clone()], Ok(vec![]));
        app.mode = Mode::Normal;
        assert!(app.handle_key(code(KeyCode::Enter)).is_empty());
        assert!(matches!(app.mode, Mode::ChooseAction { .. }));
    }

    #[test]
    fn cached_rows_load_as_previous_observation() {
        let dir = tempfile::tempdir().unwrap();
        let app = app_with(&dir, vec![session(Provider::Claude, "a", RuntimeState::Running)]);
        let v = app.selected_view().unwrap();
        assert_eq!(v.state(), RuntimeState::Unknown);
        assert_eq!(v.session.runtime.last_known_state, Some(RuntimeState::Running));
    }

    #[test]
    fn hidden_row_stays_hidden_after_rediscovery() {
        let dir = tempfile::tempdir().unwrap();
        let app = app_with(&dir, vec![session(Provider::Codex, "a", RuntimeState::Idle)]);
        let k = SessionKey::new(Provider::Codex, "a");
        // Hidden from the command line, as `agnt hide` does.
        app.store
            .update(|m| m.entry(&k).hidden_at = Some(Utc::now()))
            .unwrap();
        let mut app = App::load(&Paths::at(dir.path()));
        assert!(app.session_keys_in_order().is_empty());
        app.apply_discovery(
            Provider::Codex,
            Ok(discovery(
                vec![session(Provider::Codex, "a", RuntimeState::Running)],
                true,
            )),
        );
        assert!(app.session_keys_in_order().is_empty());
        app.show_hidden = true;
        assert_eq!(app.session_keys_in_order(), vec![k]);
    }

    #[test]
    fn discovery_failure_keeps_rows_and_marks_stale() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with(&dir, vec![]);
        app.apply_discovery(
            Provider::Claude,
            Ok(discovery(
                vec![session(Provider::Claude, "a", RuntimeState::Running)],
                true,
            )),
        );
        assert_eq!(app.selected_view().unwrap().state(), RuntimeState::Running);
        app.apply_discovery(
            Provider::Claude,
            Err(AdapterError::Timeout {
                command: "claude".into(),
                timeout_ms: 1,
            }),
        );
        let v = app.selected_view().unwrap();
        assert_eq!(v.state(), RuntimeState::Unknown);
        assert_eq!(v.session.runtime.last_known_state, Some(RuntimeState::Running));
        assert!(!app.provider_status[&Provider::Claude].ok);
    }

    #[test]
    fn incomplete_discovery_keeps_unseen_rows_complete_drops_them() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with(
            &dir,
            vec![
                session(Provider::Claude, "a", RuntimeState::Idle),
                session(Provider::Codex, "c", RuntimeState::Idle),
            ],
        );
        app.apply_discovery(
            Provider::Claude,
            Ok(discovery(
                vec![session(Provider::Claude, "b", RuntimeState::Idle)],
                false,
            )),
        );
        assert_eq!(app.session_count(), 3);
        app.apply_discovery(
            Provider::Claude,
            Ok(discovery(
                vec![session(Provider::Claude, "b", RuntimeState::Idle)],
                true,
            )),
        );
        assert_eq!(app.session_count(), 2);
        assert!(app.sessions.contains_key(&SessionKey::new(Provider::Codex, "c")));
    }

    #[test]
    fn corrupt_metadata_keeps_the_list_and_the_file() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(Paths::at(dir.path()).metadata_json(), b"{oops").unwrap();
        let app = app_with(&dir, vec![session(Provider::Claude, "a", RuntimeState::Idle)]);
        assert!(app.metadata_error.is_some());
        assert_eq!(app.session_keys_in_order().len(), 1);
        assert_eq!(
            std::fs::read(Paths::at(dir.path()).metadata_json()).unwrap(),
            b"{oops"
        );
    }

    #[test]
    fn delete_asks_and_enter_confirms() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with(&dir, vec![session(Provider::Codex, "a", RuntimeState::Stopped)]);
        app.show_history = true;
        app.ensure_selection();
        let k = SessionKey::new(Provider::Codex, "a");

        // Esc backs out; more of the opening key keeps the dialog up.
        app.handle_key(code(KeyCode::Delete));
        assert_eq!(
            app.mode,
            Mode::DeleteDialog {
                key: k.clone(),
                live: false
            }
        );
        assert!(app.handle_key(code(KeyCode::Delete)).is_empty());
        assert!(matches!(app.mode, Mode::DeleteDialog { .. }));
        assert!(app.handle_key(code(KeyCode::Esc)).is_empty());
        assert_eq!(app.mode, Mode::Normal);

        // Backspace, the Mac's "delete" key, does the same.
        app.handle_key(code(KeyCode::Backspace));
        assert!(matches!(app.mode, Mode::DeleteDialog { .. }));
        assert_eq!(
            app.handle_key(code(KeyCode::Enter)),
            vec![Effect::Delete(k.clone())]
        );
        assert_eq!(app.mode, Mode::Normal);

        // With text in the prompt, both keys edit the text instead.
        app.handle_key(key('a'));
        app.handle_key(key('b'));
        app.handle_key(code(KeyCode::Left));
        app.handle_key(code(KeyCode::Delete));
        app.handle_key(code(KeyCode::Backspace));
        assert!(app.draft.buffer.is_empty());
        assert_eq!(app.mode, Mode::Normal);
    }

    #[test]
    fn a_session_runs_in_its_own_directory() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = session(Provider::Claude, "a", RuntimeState::Stopped);
        s.cwd = PathBuf::from("/Users/me/src/reed");
        let app = app_with(&dir, vec![s]);
        assert_eq!(
            app.session_cwd(&SessionKey::new(Provider::Claude, "a")),
            PathBuf::from("/Users/me/src/reed")
        );
        assert_eq!(
            app.session_cwd(&SessionKey::new(Provider::Claude, "gone")),
            PathBuf::from(".")
        );
    }

    #[test]
    fn holding_backspace_past_the_last_character_does_not_open_the_delete_dialog() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with(&dir, vec![session(Provider::Claude, "a", RuntimeState::Idle)]);
        app.ensure_selection();
        for c in "fix".chars() {
            app.handle_key(key(c));
        }
        // Key repeat: the text goes, then the key keeps arriving.
        for _ in 0..10 {
            app.handle_key(code(KeyCode::Backspace));
        }
        assert!(app.draft.buffer.is_empty());
        assert_eq!(app.mode, Mode::Normal);

        // Once the key has rested, Backspace on the empty prompt asks again.
        app.erase_run = Instant::now().checked_sub(ERASE_SETTLE);
        app.handle_key(code(KeyCode::Backspace));
        assert!(matches!(app.mode, Mode::DeleteDialog { .. }));
    }

    #[test]
    fn typing_in_the_delete_dialog_goes_to_the_prompt_and_enter_does_not_delete() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with(&dir, vec![session(Provider::Claude, "a", RuntimeState::Idle)]);
        app.ensure_selection();
        app.handle_key(code(KeyCode::Backspace));
        assert!(matches!(app.mode, Mode::DeleteDialog { .. }));

        for c in "next task".chars() {
            app.handle_key(key(c));
        }
        assert_eq!(app.mode, Mode::Normal);
        assert_eq!(app.draft.buffer, "next task");
        let effects = app.handle_key(code(KeyCode::Enter));
        assert!(
            !effects.iter().any(|e| matches!(e, Effect::Delete(_))),
            "{effects:?}"
        );

        // Shift+Enter is typing too: it breaks the line instead of deleting.
        app.mode = Mode::Normal;
        app.draft.clear();
        app.erase_run = None;
        app.handle_key(code(KeyCode::Backspace));
        assert!(matches!(app.mode, Mode::DeleteDialog { .. }));
        let effects = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT));
        assert!(effects.is_empty(), "{effects:?}");
        assert_eq!(app.mode, Mode::Normal);
        assert_eq!(app.draft.buffer, "\n");

        // Ctrl+Enter neither deletes nor attaches: it only backs out.
        app.draft.clear();
        app.erase_run = None;
        app.handle_key(code(KeyCode::Backspace));
        let effects = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL));
        assert!(effects.is_empty(), "{effects:?}");
        assert_eq!(app.mode, Mode::Normal);

        // A paste closes it too.
        app.draft.clear();
        app.handle_key(code(KeyCode::Backspace));
        assert!(matches!(app.mode, Mode::DeleteDialog { .. }));
        app.handle_paste("pasted");
        assert_eq!(app.mode, Mode::Normal);
        assert_eq!(app.draft.buffer, "pasted");
    }

    #[test]
    fn after_a_delete_the_next_row_is_selected() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with(
            &dir,
            vec![
                session(Provider::Claude, "a", RuntimeState::Idle),
                session(Provider::Claude, "b", RuntimeState::Idle),
                session(Provider::Claude, "c", RuntimeState::Idle),
            ],
        );
        let order = app.session_keys_in_order();
        app.selected = Some(order[1].clone());
        app.apply_deleted(order[1].clone(), Ok(()));
        assert_eq!(app.selected, Some(order[2].clone()));

        // At the end of the list, the previous row.
        app.apply_deleted(order[2].clone(), Ok(()));
        assert_eq!(app.selected, Some(order[0].clone()));
    }

    #[test]
    fn a_running_session_is_stopped_then_deleted_with_the_same_keys() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with(&dir, vec![]);
        app.apply_discovery(
            Provider::Claude,
            Ok(discovery(
                vec![session(Provider::Claude, "a", RuntimeState::Running)],
                true,
            )),
        );
        // Delete, then Enter: no separate stop step. The adapter stops it.
        let k = SessionKey::new(Provider::Claude, "a");
        app.handle_key(code(KeyCode::Delete));
        assert_eq!(
            app.mode,
            Mode::DeleteDialog {
                key: k.clone(),
                live: true
            }
        );
        assert_eq!(app.handle_key(code(KeyCode::Enter)), vec![Effect::Delete(k)]);
    }

    #[test]
    fn a_confirmed_delete_forgets_the_row_and_its_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with(&dir, vec![session(Provider::Codex, "a", RuntimeState::Stopped)]);
        let k = SessionKey::new(Provider::Codex, "a");
        app.store
            .update(|m| m.entry(&k).hidden_at = Some(Utc::now()))
            .unwrap();

        app.apply_deleted(
            k.clone(),
            Err(AdapterError::CliFailed {
                command: "codex delete".into(),
                status: "1".into(),
                stderr: "nope".into(),
            }),
        );
        assert!(app.sessions.contains_key(&k));
        assert!(matches!(app.mode, Mode::Message(ref m) if m.contains("nope")));

        app.apply_deleted(k.clone(), Ok(()));
        assert!(!app.sessions.contains_key(&k));
        assert!(app.store.load().unwrap().get(&k).is_none());
        assert!(app.cache.load().unwrap().sessions.iter().all(|s| s.key != k));
    }

    #[test]
    fn enter_picks_attach_resume_or_asks() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with(&dir, vec![]);
        app.apply_discovery(
            Provider::Codex,
            Ok(discovery(
                vec![
                    session(Provider::Codex, "run", RuntimeState::Running),
                    session(Provider::Codex, "stop", RuntimeState::Stopped),
                    session(Provider::Codex, "unk", RuntimeState::Unknown),
                ],
                true,
            )),
        );
        app.selected = Some(SessionKey::new(Provider::Codex, "run"));
        assert!(matches!(
            app.handle_key(code(KeyCode::Enter)).as_slice(),
            [Effect::Attach(_)]
        ));
        // Only one open at a time; this one is done with.
        app.cancel_opening("test");
        app.selected = Some(SessionKey::new(Provider::Codex, "stop"));
        assert!(matches!(
            app.handle_key(code(KeyCode::Enter)).as_slice(),
            [Effect::Resume(_)]
        ));
        app.selected = Some(SessionKey::new(Provider::Codex, "unk"));
        assert!(app.handle_key(code(KeyCode::Enter)).is_empty());
        assert!(matches!(app.mode, Mode::ChooseAction { .. }));
    }

    #[test]
    fn search_filters_rows_and_esc_clears() {
        let dir = tempfile::tempdir().unwrap();
        let mut a = session(Provider::Claude, "a", RuntimeState::Idle);
        a.title = Some("Fix the auth handler".into());
        let mut b = session(Provider::Codex, "b", RuntimeState::Idle);
        b.title = Some("flaky test".into());
        let mut app = app_with(&dir, vec![a, b]);
        app.handle_key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL));
        for c in "flaky".chars() {
            app.handle_key(key(c));
        }
        assert_eq!(
            app.session_keys_in_order(),
            vec![SessionKey::new(Provider::Codex, "b")]
        );
        app.handle_key(code(KeyCode::Esc));
        assert_eq!(app.session_keys_in_order().len(), 2);
    }

    #[test]
    fn rows_group_by_state_with_counts() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with(&dir, vec![]);
        app.apply_discovery(
            Provider::Claude,
            Ok(discovery(
                vec![
                    session(Provider::Claude, "1", RuntimeState::WaitingInput),
                    session(Provider::Claude, "2", RuntimeState::WaitingApproval),
                    session(Provider::Claude, "3", RuntimeState::Idle),
                ],
                true,
            )),
        );
        let rows = app.rows();
        assert!(matches!(&rows[0], ListRow::Group(h) if h.label == "Needs you" && h.count == 2));
        assert!(matches!(&rows[3], ListRow::Group(h) if h.label == "Idle" && h.count == 1));
    }

    fn at(cwd: &str, id: &str, state: RuntimeState) -> Session {
        let mut s = Session::new(SessionKey::new(Provider::Claude, id), cwd);
        s.runtime = Runtime::observed(state, "test", Utc::now());
        s.origin = Origin::Discovered;
        s
    }

    fn history_row(cwd: &str, id: &str) -> Session {
        let mut s = Session::new(SessionKey::new(Provider::Codex, id), cwd);
        s.runtime = Runtime::observed(RuntimeState::Unknown, "rollout file", Utc::now());
        s.origin = Origin::History;
        s
    }

    /// Saved history outnumbers live work heavily, so it is folded away and
    /// its heading still says how much is behind it.
    #[test]
    fn history_is_folded_until_z() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with(&dir, vec![]);
        app.apply_discovery(
            Provider::Claude,
            Ok(Discovery {
                sessions: vec![
                    at("/Users/me/src/reed", "live", RuntimeState::WaitingApproval),
                    at("/Users/me/src/reed", "done", RuntimeState::Stopped),
                ],
                scope_note: "test".into(),
                complete: true,
            }),
        );
        app.apply_discovery(
            Provider::Codex,
            Ok(Discovery {
                sessions: vec![
                    history_row("/Users/me/src/reed", "old1"),
                    history_row("/Users/me/src/reed", "old2"),
                ],
                scope_note: "test".into(),
                complete: true,
            }),
        );

        assert_eq!(app.shown_and_folded(), (1, 3));
        assert_eq!(app.session_keys_in_order().len(), 1);

        // The folded groups still appear, marked and counted.
        let folded: Vec<GroupHeader> = app
            .rows()
            .into_iter()
            .filter_map(|r| match r {
                ListRow::Group(h) if h.collapsed => Some(h),
                _ => None,
            })
            .collect();
        assert_eq!(folded.len(), 2);
        assert_eq!(folded.iter().map(|h| h.count).sum::<usize>(), 3);

        app.handle_key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL));
        assert_eq!(app.shown_and_folded(), (4, 0));
        assert_eq!(app.session_keys_in_order().len(), 4);
    }

    /// The bug this nearly shipped with: every row loaded from the cache is
    /// Unknown until the first refresh answers, so folding on the state alone
    /// empties the list on a cold start.
    #[test]
    fn cached_rows_are_not_mistaken_for_history() {
        let dir = tempfile::tempdir().unwrap();
        let app = app_with(
            &dir,
            vec![
                session(Provider::Claude, "a", RuntimeState::Running),
                session(Provider::Claude, "b", RuntimeState::Idle),
            ],
        );
        // Loading marks them stale, so both read Unknown.
        assert!(app.views().iter().all(|v| v.state() == RuntimeState::Unknown));
        // They are still listed: the provider had them, so they are not history.
        assert_eq!(app.shown_and_folded(), (2, 0));
        assert_eq!(app.session_keys_in_order().len(), 2);
    }

    /// The cursor wraps at both ends, so a long list never needs a key to get
    /// back to the top.
    #[test]
    fn the_cursor_is_cyclic() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with(&dir, vec![]);
        app.apply_discovery(
            Provider::Claude,
            Ok(Discovery {
                sessions: vec![
                    at("/Users/me/src/reed", "a", RuntimeState::WaitingApproval),
                    at("/Users/me/src/reed", "b", RuntimeState::Running),
                    at("/Users/me/src/reed", "c", RuntimeState::Idle),
                ],
                scope_note: "test".into(),
                complete: true,
            }),
        );
        let order = app.session_keys_in_order();
        assert_eq!(order.len(), 3);

        app.selected = Some(order[0].clone());
        // Up from the first row lands on the last.
        app.handle_key(code(KeyCode::Up));
        assert_eq!(app.selected.as_ref(), Some(&order[2]));
        // Down from the last comes back to the first.
        app.handle_key(code(KeyCode::Down));
        assert_eq!(app.selected.as_ref(), Some(&order[0]));

        // And a full lap returns where it started.
        for _ in 0..order.len() {
            app.handle_key(code(KeyCode::Down));
        }
        assert_eq!(app.selected.as_ref(), Some(&order[0]));
    }

    /// The header counts what is on screen, folded history included as its
    /// own tally rather than silently missing from the total.
    #[test]
    fn the_header_summarises_what_is_listed() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with(&dir, vec![]);
        app.apply_discovery(
            Provider::Claude,
            Ok(Discovery {
                sessions: vec![
                    at("/Users/me/src/reed", "a", RuntimeState::WaitingApproval),
                    at("/Users/me/src/reed", "b", RuntimeState::Idle),
                    at("/Users/me/src/reed", "c", RuntimeState::Stopped),
                ],
                scope_note: "test".into(),
                complete: true,
            }),
        );
        assert_eq!(
            app.state_summary(),
            vec![
                (Some(RuntimeState::WaitingApproval), 1),
                (Some(RuntimeState::Idle), 1),
                (None, 1)
            ]
        );

        app.handle_key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL));
        assert_eq!(
            app.state_summary(),
            vec![
                (Some(RuntimeState::WaitingApproval), 1),
                (Some(RuntimeState::Idle), 1),
                (Some(RuntimeState::Stopped), 1)
            ]
        );
    }

    /// Tab moves between the two views the list is built around, plus the
    /// workflow grouping, and comes back round.
    #[test]
    fn tab_cycles_the_views() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with(&dir, vec![]);
        assert_eq!(app.view, View::Status);
        app.handle_key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL));
        assert_eq!(app.view, View::Repository);
        app.handle_key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL));
        assert_eq!(app.view, View::Workflow);
        app.handle_key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL));
        assert_eq!(app.view, View::Status);
    }

    #[test]
    fn the_repository_view_groups_by_repo_and_tallies_each_one() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with(&dir, vec![]);
        app.apply_discovery(
            Provider::Claude,
            Ok(Discovery {
                sessions: vec![
                    at("/Users/me/src/reed", "a", RuntimeState::WaitingApproval),
                    at(
                        "/Users/me/src/reed/.claude/worktrees/slo",
                        "b",
                        RuntimeState::Idle,
                    ),
                    at("/Users/me/src/reed", "c", RuntimeState::Stopped),
                    at("/Users/me/src/agnt", "d", RuntimeState::Running),
                ],
                scope_note: "test".into(),
                complete: true,
            }),
        );
        app.view = View::Repository;
        let rows = app.rows();

        // A worktree belongs to its repository, not to a group of its own.
        let groups: Vec<&GroupHeader> = rows
            .iter()
            .filter_map(|r| match r {
                ListRow::Group(h) => Some(h),
                _ => None,
            })
            .collect();
        assert_eq!(groups.len(), 2);
        let reed = groups.iter().find(|h| h.label == "reed").unwrap();
        assert_eq!(reed.count, 3);
        assert_eq!((reed.needs_you, reed.idle, reed.resting), (1, 1, 1));
        let agnt = groups.iter().find(|h| h.label == "agnt").unwrap();
        assert_eq!((agnt.count, agnt.running), (1, 1));

        // Inside a repository the row that needs you comes first.
        let first = rows
            .iter()
            .skip_while(|r| !matches!(r, ListRow::Group(h) if h.label == "reed"))
            .nth(1)
            .unwrap();
        assert!(matches!(first, ListRow::Session(v) if v.state() == RuntimeState::WaitingApproval));
    }

    /// Alphabetical repository order buries the work; the repo holding
    /// something that needs you has to come first.
    #[test]
    fn repositories_are_ordered_by_what_is_in_them() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with(&dir, vec![]);
        let old = Utc::now() - chrono::Duration::days(200);
        let recent = Utc::now() - chrono::Duration::minutes(5);

        let mut history = at("/Users/me/src/aaa-archive", "h", RuntimeState::Unknown);
        history.last_activity_at = Some(old);
        let mut busy = at("/Users/me/src/zzz-reed", "w", RuntimeState::WaitingApproval);
        busy.last_activity_at = Some(recent);
        let mut middling = at("/Users/me/src/mmm-notes", "i", RuntimeState::Idle);
        middling.last_activity_at = Some(recent);

        app.apply_discovery(
            Provider::Claude,
            Ok(Discovery {
                sessions: vec![history, busy, middling],
                scope_note: "test".into(),
                complete: true,
            }),
        );
        app.view = View::Repository;
        let labels: Vec<String> = app
            .rows()
            .iter()
            .filter_map(|r| match r {
                ListRow::Group(h) => Some(h.label.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(labels, vec!["zzz-reed", "mmm-notes", "aaa-archive"]);
    }

    #[test]
    fn the_status_view_still_groups_by_state() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with(&dir, vec![]);
        app.apply_discovery(
            Provider::Claude,
            Ok(Discovery {
                sessions: vec![
                    at("/Users/me/src/reed", "a", RuntimeState::WaitingApproval),
                    at("/Users/me/src/agnt", "d", RuntimeState::Running),
                ],
                scope_note: "test".into(),
                complete: true,
            }),
        );
        assert_eq!(app.view, View::Status);
        let labels: Vec<String> = app
            .rows()
            .iter()
            .filter_map(|r| match r {
                ListRow::Group(h) => Some(h.label.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(labels, vec!["Needs you", "Working"]);
    }

    /// Switching views must not lose the row you were on.
    #[test]
    fn the_selection_survives_a_view_change() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with(&dir, vec![]);
        app.apply_discovery(
            Provider::Claude,
            Ok(Discovery {
                sessions: vec![
                    at("/Users/me/src/reed", "a", RuntimeState::WaitingApproval),
                    at("/Users/me/src/agnt", "d", RuntimeState::Running),
                ],
                scope_note: "test".into(),
                complete: true,
            }),
        );
        app.selected = Some(SessionKey::new(Provider::Claude, "d"));
        app.handle_key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL));
        assert_eq!(app.selected, Some(SessionKey::new(Provider::Claude, "d")));
        app.handle_key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL));
        assert_eq!(app.selected, Some(SessionKey::new(Provider::Claude, "d")));
    }

    /// Typing a task and pressing Enter is the whole flow: no key to open the
    /// prompt, no agent name, no path.
    #[test]
    fn typing_a_task_and_enter_starts_a_session() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with(&dir, vec![]);
        app.shell_cwd = dir.path().to_path_buf();

        for c in "fix the flaky test".chars() {
            app.handle_key(key(c));
        }
        assert_eq!(app.draft.buffer, "fix the flaky test");
        let effects = app.handle_key(code(KeyCode::Enter));
        match effects.as_slice() {
            [Effect::Start { provider, request }] => {
                assert_eq!(*provider, Provider::Claude);
                assert_eq!(request.prompt.as_deref(), Some("fix the flaky test"));
                assert_eq!(request.cwd, dir.path());
            }
            other => panic!("unexpected {other:?}"),
        }
        assert_eq!(app.mode, Mode::Normal);
        // The prompt clears once the task is on its way.
        assert!(app.draft.buffer.is_empty());
    }

    /// Enter is overloaded on whether the prompt has anything in it, so a
    /// prompt holding only spaces must not swallow the row action.
    #[test]
    fn enter_on_a_blank_prompt_acts_on_the_row() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with(&dir, vec![session(Provider::Claude, "a", RuntimeState::Running)]);
        app.apply_discovery(
            Provider::Claude,
            Ok(Discovery {
                sessions: vec![at("/Users/me/src/reed", "a", RuntimeState::Running)],
                scope_note: "test".into(),
                complete: true,
            }),
        );
        app.handle_key(key(' '));
        assert!(matches!(
            app.handle_key(code(KeyCode::Enter)).as_slice(),
            [Effect::Attach(_)]
        ));
    }

    #[test]
    fn tab_switches_agent_and_shift_tab_opens_the_shell() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with(&dir, vec![]);
        app.shell_cwd = dir.path().to_path_buf();

        app.handle_key(code(KeyCode::Tab));
        assert_eq!(app.draft.provider, Provider::Codex);
        app.handle_key(code(KeyCode::Tab));
        assert_eq!(app.draft.provider, Provider::Claude);

        for c in "fix the".chars() {
            app.handle_key(key(c));
        }
        // Opening shell mode asks for a shell, because there is none yet.
        assert_eq!(app.handle_key(code(KeyCode::BackTab)), vec![Effect::StartShell]);
        assert_eq!(app.input_mode, InputMode::Shell);

        // Coming back leaves the half-typed task where it was.
        app.handle_key(code(KeyCode::BackTab));
        assert_eq!(app.input_mode, InputMode::Task);
        assert_eq!(app.draft.buffer, "fix the");
    }

    /// A shell that failed to start says so and does not leave the user in a
    /// mode with nothing in it.
    #[test]
    fn a_shell_that_will_not_start_says_so_and_hands_the_mode_back() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with(&dir, vec![]);
        app.input_mode = InputMode::Shell;
        app.open_shell(Path::new("/nonexistent/definitely-not-a-shell"), 24, 80, || {});

        assert!(app.pty.is_none());
        assert_eq!(app.input_mode, InputMode::Task);
        let notice = app.notice.clone().unwrap_or_default();
        assert!(notice.contains("definitely-not-a-shell"), "{notice}");
    }

    /// The real thing, through the app: the shell runs, every key reaches it
    /// rather than the list, and where it ends up is where a session starts.
    #[tokio::test]
    async fn keys_reach_the_embedded_shell_and_the_directory_follows_it() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("sub");
        std::fs::create_dir(&sub).unwrap();
        let mut app = app_with(&dir, vec![session(Provider::Claude, "a", RuntimeState::Idle)]);
        app.shell_cwd = dir.path().to_path_buf();

        assert_eq!(app.handle_key(code(KeyCode::BackTab)), vec![Effect::StartShell]);
        app.open_shell(Path::new("/bin/sh"), 24, 80, || {});
        if app.pty.is_none() {
            eprintln!("no pty available here; skipping");
            return;
        }

        for _ in 0..100 {
            if app.pty.as_ref().and_then(PtyShell::cwd).is_some() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }

        for c in "cd sub".chars() {
            app.handle_key(key(c));
        }
        app.handle_key(code(KeyCode::Enter));

        let mut moved = false;
        for _ in 0..100 {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            app.sync_shell_cwd();
            if app.shell_cwd.canonicalize().ok() == sub.canonicalize().ok() {
                moved = true;
                break;
            }
        }
        assert!(
            moved,
            "the shell did not move; screen was:\n{}",
            app.pty.unwrap().parser().lock().unwrap().screen().contents()
        );
        assert_eq!(
            app.new_session_cwd().canonicalize().unwrap(),
            sub.canonicalize().unwrap()
        );

        // Ctrl+T is a list action in task mode; in shell mode it is the
        // shell's, so the view must not move. Sent last: a shell without line
        // editing (dash) keeps it as a literal byte in the next command.
        let view = app.view;
        app.handle_key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL));
        assert_eq!(app.view, view);
    }

    /// `exit` gives the text area back to the task prompt instead of leaving
    /// a dead screen in it, and hands over the directory the shell reached.
    #[tokio::test]
    async fn exiting_the_shell_gives_the_text_area_back() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("sub");
        std::fs::create_dir(&sub).unwrap();
        let mut app = app_with(&dir, vec![]);
        app.shell_cwd = dir.path().to_path_buf();
        app.input_mode = InputMode::Shell;
        app.open_shell(Path::new("/bin/sh"), 24, 80, || {});
        if app.pty.is_none() {
            eprintln!("no pty available here; skipping");
            return;
        }

        // Resizing a live shell is accepted; the box follows the window.
        app.fit_shell(10, 40);

        app.pty.as_mut().unwrap().send(b"cd sub\r");
        for _ in 0..100 {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            app.sync_shell_cwd();
            if app.shell_cwd.canonicalize().ok() == sub.canonicalize().ok() {
                break;
            }
        }

        app.pty.as_mut().unwrap().send(b"exit\r");
        for _ in 0..100 {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            app.poll_shell_cwd();
            app.reap_shell();
            if app.pty.is_none() {
                break;
            }
        }
        assert!(app.pty.is_none(), "the shell was never reaped");
        assert_eq!(app.input_mode, InputMode::Task);
        // The directory it reached before exiting is where the next
        // session starts — read while it was alive, since a dead process
        // cannot be asked.
        assert_eq!(
            app.new_session_cwd().canonicalize().unwrap(),
            sub.canonicalize().unwrap()
        );
    }

    /// Every printable key belongs to the prompt, so an action key that is
    /// not a chord would eat a letter out of the task text.
    #[test]
    fn plain_letters_never_act_they_only_type() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with(&dir, vec![session(Provider::Claude, "a", RuntimeState::Idle)]);
        let before = app.view;
        for c in "trofxgly".chars() {
            app.handle_key(key(c));
        }
        assert_eq!(app.draft.buffer, "trofxgly");
        assert_eq!(app.view, before);
        assert_eq!(app.mode, Mode::Normal);
        assert!(!app.show_history);
        assert!(!app.show_hidden);
    }

    /// The chords a text field owes its user stay with the text.
    #[test]
    fn ctrl_u_and_ctrl_w_edit_the_prompt() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with(&dir, vec![]);
        for c in "fix the flaky test".chars() {
            app.handle_key(key(c));
        }
        app.handle_key(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL));
        assert_eq!(app.draft.buffer, "fix the flaky ");
        app.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        assert!(app.draft.buffer.is_empty());
    }

    /// Ctrl+C clears what is typed before it quits.
    #[test]
    fn ctrl_c_clears_the_prompt_before_quitting() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with(&dir, vec![]);
        for c in "half a task".chars() {
            app.handle_key(key(c));
        }
        assert!(app.handle_key(ctrl('c')).is_empty());
        assert!(app.draft.buffer.is_empty());
        assert!(!app.should_quit);
        assert!(matches!(app.handle_key(ctrl('c')).as_slice(), [Effect::Quit]));

        let mut app = app_with(&dir, vec![]);
        app.handle_key(ctrl('f'));
        app.handle_key(key('x'));
        app.handle_key(ctrl('c'));
        assert!(app.query.is_empty());
        assert!(!app.should_quit);
    }

    /// A paste lands in the prompt whole; its line breaks do not start a session.
    #[test]
    fn a_paste_goes_into_the_prompt_without_submitting() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with(&dir, vec![]);
        app.handle_key(key('>'));
        let big = "line one\r\nline two\n".repeat(5000);
        let effects = app.handle_event(Event::Paste(big.clone()));
        assert!(effects.is_empty());
        assert_eq!(app.draft.buffer, format!(">{}", big.replace("\r\n", "\n")));
        // The caret is after the paste, so typing continues from there.
        app.handle_key(key('!'));
        assert!(app.draft.buffer.ends_with("two\n!"));

        app.handle_key(ctrl('f'));
        app.handle_event(Event::Paste("a\nb".into()));
        assert_eq!(app.query, "a b");
    }

    /// Left and Right move the caret, and typing and deleting happen there.
    #[test]
    fn arrows_move_the_caret_in_the_prompt() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with(&dir, vec![]);
        for c in "fix tst".chars() {
            app.handle_key(key(c));
        }
        app.handle_key(code(KeyCode::Left));
        app.handle_key(code(KeyCode::Left));
        app.handle_key(key('e'));
        assert_eq!(app.draft.buffer, "fix test");

        app.handle_key(code(KeyCode::Home));
        app.handle_key(code(KeyCode::Delete));
        app.handle_key(key('m'));
        assert_eq!(app.draft.buffer, "mix test");

        // Backspace at the start has nothing before it; while there is text
        // it never falls through to deleting the selected session.
        app.handle_key(code(KeyCode::Left));
        app.handle_key(code(KeyCode::Backspace));
        assert_eq!(app.draft.buffer, "mix test");
        assert_eq!(app.mode, Mode::Normal);

        app.handle_key(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::CONTROL));
        app.handle_key(code(KeyCode::Right));
        app.handle_key(key('s'));
        assert_eq!(app.draft.buffer, "mix tests");

        // Ctrl+W deletes the word before the caret, not the last word.
        for _ in 0..5 {
            app.handle_key(code(KeyCode::Left));
        }
        app.handle_key(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL));
        assert_eq!(app.draft.buffer, "tests");
        assert_eq!(app.draft.cursor(), 0);
    }

    #[test]
    fn the_caret_handles_wide_characters() {
        let mut d = NewSession::new(Provider::Claude);
        for c in "日本語".chars() {
            d.insert(c);
        }
        d.left();
        d.backspace();
        assert_eq!(d.buffer, "日語");
        d.insert('é');
        assert_eq!(d.buffer, "日é語");
        d.right();
        assert_eq!(d.cursor(), d.buffer.len());
    }

    /// Shift+Enter breaks the line; plain Enter still starts the session
    /// with the whole multi-line task.
    #[test]
    fn shift_enter_breaks_the_line_and_enter_starts() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with(&dir, vec![]);
        app.shell_cwd = dir.path().to_path_buf();
        for c in "fix it".chars() {
            app.handle_key(key(c));
        }
        assert!(
            app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT))
                .is_empty()
        );
        app.handle_key(key('a'));
        // Where Shift+Enter is not told apart, Alt+Enter and Ctrl+J do it.
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT));
        app.handle_key(key('b'));
        app.handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::CONTROL));
        app.handle_key(key('c'));
        assert_eq!(app.draft.buffer, "fix it\na\nb\nc");

        // Ctrl+W stops at a line break.
        app.handle_key(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL));
        assert_eq!(app.draft.buffer, "fix it\na\nb\n");

        match app.handle_key(code(KeyCode::Enter)).as_slice() {
            [Effect::Start { request, .. }] => {
                assert_eq!(request.prompt.as_deref(), Some("fix it\na\nb"));
            }
            other => panic!("expected a start, got {other:?}"),
        }
    }

    #[test]
    fn ctrl_chords_reach_the_actions() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with(&dir, vec![session(Provider::Claude, "a", RuntimeState::Idle)]);

        app.handle_key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL));
        assert_eq!(app.view, View::Repository);

        // Ctrl+O shows everything folded away, and hides it all again.
        app.handle_key(ctrl('o'));
        assert!(app.show_history && app.show_hidden);
        app.handle_key(ctrl('o'));
        assert!(!app.show_history && !app.show_hidden);

        app.handle_key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL));
        assert_eq!(app.mode, Mode::Search);
        app.handle_key(code(KeyCode::Esc));

        assert!(matches!(
            app.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL))
                .as_slice(),
            [Effect::Refresh]
        ));

        // The prompt was never touched by any of it.
        assert!(app.draft.buffer.is_empty());
    }

    /// `?` opens the key list, but only when it is not the start of a task.
    #[test]
    fn question_mark_opens_shortcuts_only_on_an_empty_prompt() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with(&dir, vec![]);
        app.handle_key(key('?'));
        assert_eq!(app.mode, Mode::Shortcuts);
        app.handle_key(key(' '));
        assert_eq!(app.mode, Mode::Normal);

        for c in "why".chars() {
            app.handle_key(key(c));
        }
        app.handle_key(key('?'));
        assert_eq!(app.draft.buffer, "why?");
        assert_eq!(app.mode, Mode::Normal);
    }

    /// A provider that can only start interactively hands a plan back to the
    /// loop instead of inventing a row for a session that has no id yet.
    #[test]
    fn an_interactive_start_becomes_a_run_plan_effect() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with(&dir, vec![]);
        let plan = AttachPlan {
            program: "/usr/bin/codex".into(),
            args: vec!["fix the test".into()],
            cwd: Some("/tmp".into()),
            note: "Codex starts interactively.".into(),
        };
        let effects = app.absorb(AppEvent::Started {
            provider: Provider::Codex,
            cwd: "/tmp".into(),
            result: Ok(StartOutcome::Interactive(plan.clone())),
        });
        match effects.as_slice() {
            [Effect::RunPlan(p)] => assert_eq!(**p, plan),
            other => panic!("unexpected {other:?}"),
        }
        assert_eq!(app.session_count(), 0);
    }

    #[test]
    fn a_background_start_adds_the_row_without_a_plan() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with(&dir, vec![]);
        let key = SessionKey::new(Provider::Claude, "new-1");
        let effects = app.absorb(AppEvent::Started {
            provider: Provider::Claude,
            cwd: "/tmp".into(),
            result: Ok(StartOutcome::Started(crate::providers::StartResult {
                key: key.clone(),
                handle: None,
            })),
        });
        assert!(matches!(effects.as_slice(), [Effect::Refresh]));
        assert_eq!(app.session_count(), 1);
        assert_eq!(app.selected.as_ref(), Some(&key));
        assert!(app.has_starting());
    }

    fn start(app: &mut App, id: &str) -> SessionKey {
        let key = SessionKey::new(Provider::Claude, id);
        app.apply_started(
            Provider::Claude,
            "/tmp".into(),
            Ok(StartOutcome::Started(crate::providers::StartResult {
                key: key.clone(),
                handle: None,
            })),
        );
        key
    }

    /// The timer refreshes often while something is live, rarely while
    /// nothing is, and never on top of a refresh in flight.
    #[test]
    fn the_timer_refreshes_often_while_a_session_is_working_or_waiting() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with(&dir, vec![]);
        let list = |app: &mut App, state| {
            app.apply_discovery(
                Provider::Claude,
                Ok(discovery(vec![session(Provider::Claude, "a", state)], true)),
            )
        };
        list(&mut app, RuntimeState::Running);
        let before = Instant::now();
        let first = app.next_auto_refresh().unwrap();
        assert!(
            first >= before && first <= Instant::now(),
            "nothing refreshed yet: due now"
        );

        let now = Instant::now();
        app.last_refresh_done = Some(now);
        assert_eq!(app.next_auto_refresh(), Some(now + AUTO_REFRESH_ACTIVE));
        list(&mut app, RuntimeState::WaitingInput);
        assert_eq!(app.next_auto_refresh(), Some(now + AUTO_REFRESH_ACTIVE));

        // One failed poll leaves the rows unconfirmed, not the timer slower.
        app.apply_discovery(
            Provider::Claude,
            Err(AdapterError::CliMissing {
                binary: "claude".into(),
            }),
        );
        assert_eq!(app.next_auto_refresh(), Some(now + AUTO_REFRESH_ACTIVE));

        // Idle has finished its turn and does not change by itself.
        list(&mut app, RuntimeState::Idle);
        assert_eq!(app.next_auto_refresh(), Some(now + AUTO_REFRESH_QUIET));
        list(&mut app, RuntimeState::Stopped);
        assert_eq!(app.next_auto_refresh(), Some(now + AUTO_REFRESH_QUIET));

        assert!(app.begin_refresh());
        assert_eq!(app.next_auto_refresh(), None, "never while one is in flight");
    }

    #[test]
    fn only_an_announced_refresh_saves_the_cache() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with(&dir, vec![]);
        let cached = || {
            CacheStore::new(&Paths::at(dir.path()))
                .load()
                .unwrap()
                .sessions
                .len()
        };
        let found = || AppEvent::Discovered {
            provider: Provider::Claude,
            result: Ok(discovery(
                vec![session(Provider::Claude, "a", RuntimeState::Running)],
                true,
            )),
        };

        assert!(app.begin_quiet_refresh());
        app.absorb(found());
        assert_eq!(cached(), 0, "the timer's refresh does not write");
        app.absorb(AppEvent::RefreshDone);

        assert!(app.begin_refresh());
        app.absorb(found());
        assert_eq!(cached(), 1, "an announced refresh does");
    }

    #[test]
    fn a_refresh_that_drops_the_selected_row_selects_its_neighbour() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with(&dir, vec![]);
        let all = ["a", "b", "c", "d"];
        let list = |app: &mut App, ids: &[&str]| {
            let rows = ids
                .iter()
                .map(|id| session(Provider::Claude, id, RuntimeState::Running))
                .collect();
            app.apply_discovery(Provider::Claude, Ok(discovery(rows, true)));
        };
        list(&mut app, &all);
        let order = app.session_keys_in_order();
        app.selected = Some(order[1].clone());

        let remaining: Vec<&str> = all
            .iter()
            .copied()
            .filter(|id| *id != order[1].native_session_id)
            .collect();
        list(&mut app, &remaining);
        assert_eq!(
            app.selected.as_ref(),
            Some(&order[2]),
            "the row below takes its place"
        );

        app.selected = Some(order[3].clone());
        let remaining: Vec<&str> = remaining
            .into_iter()
            .filter(|id| *id != order[3].native_session_id)
            .collect();
        list(&mut app, &remaining);
        assert_eq!(
            app.selected.as_ref(),
            Some(&order[2]),
            "the row above, at the end"
        );
    }

    #[test]
    fn a_failed_reread_keeps_the_conversation_shown() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with(&dir, vec![]);
        let key = SessionKey::new(Provider::Claude, "a");
        let turns = vec![Turn::new(crate::transcript::Role::User, "hi")];
        let failed = || {
            Err(AdapterError::CliMissing {
                binary: "claude".into(),
            })
        };
        app.absorb(AppEvent::Conversed {
            key: key.clone(),
            result: failed(),
        });
        assert_eq!(
            app.conversations.get(&key),
            Some(&vec![]),
            "first read failed: empty"
        );

        app.absorb(AppEvent::Conversed {
            key: key.clone(),
            result: Ok(turns.clone()),
        });
        app.absorb(AppEvent::Conversed {
            key: key.clone(),
            result: failed(),
        });
        assert_eq!(app.conversations.get(&key), Some(&turns));
    }

    /// A quiet refresh stops being quiet when the user asks for one on top
    /// of it, and every refresh ends unannounced.
    #[test]
    fn a_refresh_asked_for_during_a_quiet_one_is_announced() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with(&dir, vec![]);
        assert!(app.begin_quiet_refresh());
        assert!(!app.refresh_announced());
        assert!(!app.begin_quiet_refresh(), "the timer does not queue");
        assert!(!app.refresh_queued);
        assert!(!app.begin_refresh());
        assert!(app.refresh_announced(), "someone is waiting on the queued one");
        app.absorb(AppEvent::RefreshDone);
        assert!(!app.refresh_quiet);
        assert!(app.last_refresh_done.is_some());
    }

    /// The conversation pane follows a live session: each refresh reads the
    /// selected one again. A stopped one is read once.
    #[test]
    fn refreshes_reread_the_conversation_when_it_may_have_grown() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with(&dir, vec![]);
        let key = SessionKey::new(Provider::Claude, "a");
        let list = |app: &mut App, state| {
            app.apply_discovery(
                Provider::Claude,
                Ok(discovery(vec![session(Provider::Claude, "a", state)], true)),
            )
        };
        // Answer the read in flight, as the event loop would.
        let read = |app: &mut App| {
            let asked = app.take_conversation_request();
            if let Some(k) = &asked {
                app.absorb(AppEvent::Conversed {
                    key: k.clone(),
                    result: Ok(vec![]),
                });
            }
            asked.is_some()
        };
        let timer = |app: &mut App, state| {
            assert!(app.begin_quiet_refresh());
            list(app, state);
            app.absorb(AppEvent::RefreshDone);
        };

        list(&mut app, RuntimeState::Running);
        assert_eq!(app.take_conversation_request(), Some(key.clone()));
        timer(&mut app, RuntimeState::Running);
        assert!(
            app.take_conversation_request().is_none(),
            "one read of a key at a time"
        );
        app.absorb(AppEvent::Conversed {
            key: key.clone(),
            result: Ok(vec![]),
        });
        assert!(read(&mut app), "the refresh's read goes once the first lands");

        timer(&mut app, RuntimeState::Running);
        assert!(read(&mut app), "a working session is still writing");

        timer(&mut app, RuntimeState::WaitingInput);
        assert!(read(&mut app), "the turn written on starting to wait");
        timer(&mut app, RuntimeState::WaitingInput);
        assert!(!read(&mut app), "waiting does not write");

        timer(&mut app, RuntimeState::Idle);
        assert!(read(&mut app), "the turn written on finishing");
        timer(&mut app, RuntimeState::Idle);
        assert!(!read(&mut app), "idle does not change by itself");

        // Ctrl+R, or the return from an attached CLI, always reads it.
        assert!(app.begin_refresh());
        list(&mut app, RuntimeState::Idle);
        app.absorb(AppEvent::RefreshDone);
        assert!(read(&mut app));
    }

    #[test]
    fn a_listing_taken_before_a_delete_does_not_bring_the_row_back() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with(&dir, vec![]);
        let key = SessionKey::new(Provider::Claude, "a");
        let listed = || discovery(vec![session(Provider::Claude, "a", RuntimeState::Running)], true);
        app.apply_discovery(Provider::Claude, Ok(listed()));

        assert!(app.begin_quiet_refresh());
        app.apply_deleted(key.clone(), Ok(()));
        app.apply_discovery(Provider::Claude, Ok(listed()));
        assert!(!app.sessions.contains_key(&key));
        app.absorb(AppEvent::RefreshDone);

        // A later listing is believed.
        app.apply_discovery(Provider::Claude, Ok(listed()));
        assert!(app.sessions.contains_key(&key));
    }

    /// The listing that confirms a started session replaces Starting with
    /// the provider's state, and the list stops polling.
    #[test]
    fn discovery_replaces_starting_with_the_provider_state() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with(&dir, vec![]);
        let key = start(&mut app, "new-1");
        assert!(app.begin_refresh());
        app.apply_discovery(
            Provider::Claude,
            Ok(discovery(
                vec![session(Provider::Claude, "new-1", RuntimeState::Running)],
                true,
            )),
        );
        assert_eq!(app.sessions[&key].runtime.state, RuntimeState::Running);
        assert!(!app.has_starting());
    }

    /// A refresh already in flight when the session started answers with a
    /// listing taken before it existed. That must neither drop the row nor
    /// be the last word: another refresh follows.
    #[test]
    fn a_refresh_older_than_the_start_keeps_the_row_and_runs_again() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with(&dir, vec![]);
        assert!(app.begin_refresh());
        std::thread::sleep(std::time::Duration::from_millis(2));
        let key = start(&mut app, "new-1");
        // The refresh the start asks for is queued behind the one in flight.
        assert!(!app.begin_refresh());
        app.apply_discovery(Provider::Claude, Ok(discovery(vec![], true)));
        assert_eq!(app.sessions[&key].runtime.state, RuntimeState::Starting);
        assert!(matches!(
            app.absorb(AppEvent::RefreshDone).as_slice(),
            [Effect::Refresh, Effect::ReadWorkspaces(_)]
        ));
        // A refresh asked for after the start is evidence: a complete listing
        // without the row means it is gone.
        assert!(app.begin_refresh());
        app.apply_discovery(Provider::Claude, Ok(discovery(vec![], true)));
        assert!(!app.sessions.contains_key(&key));
        assert!(app.absorb(AppEvent::RefreshDone).is_empty());
    }

    #[test]
    fn esc_clears_the_prompt_without_starting_anything() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with(&dir, vec![]);
        for c in "half typed".chars() {
            app.handle_key(key(c));
        }
        assert!(app.handle_key(code(KeyCode::Esc)).is_empty());
        assert!(app.draft.buffer.is_empty());
        assert_eq!(app.mode, Mode::Normal);
    }

    // ----- working directories ----------------------------------------

    const FAST: std::time::Duration = std::time::Duration::from_millis(20);

    fn workspace(branch: &str) -> Workspace {
        Workspace {
            branch: Some(branch.into()),
            changes: crate::model::Changes::Counted {
                files: 2,
                lines: Some((10, 3)),
                untracked: 0,
            },
        }
    }

    fn live_and_stopped(dir: &tempfile::TempDir, tree: &Path) -> App {
        let mut app = app_with(dir, vec![]);
        let cwd = tree.to_str().unwrap();
        app.apply_discovery(
            Provider::Claude,
            Ok(discovery(
                vec![
                    at(cwd, "a", RuntimeState::Running),
                    at(cwd, "b", RuntimeState::WaitingInput),
                    at(cwd, "c", RuntimeState::Stopped),
                ],
                true,
            )),
        );
        app
    }

    /// The directories each listing asks to read.
    fn reads(effects: &[Effect]) -> Vec<PathBuf> {
        effects
            .iter()
            .flat_map(|e| match e {
                Effect::ReadWorkspaces(dirs) => dirs.clone(),
                _ => Vec::new(),
            })
            .collect()
    }

    #[test]
    fn each_listing_reads_live_directories_once_until_the_read_lands() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = live_and_stopped(&dir, Path::new("/srv/proj"));
        let mut other = at("/srv/old", "d", RuntimeState::Stopped);
        other.origin = Origin::History;
        app.sessions.insert(other.key.clone(), other);
        let cwd = PathBuf::from("/srv/proj");
        // History is never read, and a read under way is not doubled.
        assert_eq!(reads(&app.absorb(AppEvent::RefreshDone)), vec![cwd.clone()]);
        assert!(reads(&app.absorb(AppEvent::RefreshDone)).is_empty());
        app.workspaces.apply_read(&cwd, Ok(Some(workspace("feat"))), FAST);
        // Read just now: not again until its wait is over, or after Ctrl+R.
        assert!(reads(&app.absorb(AppEvent::RefreshDone)).is_empty());
        app.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL));
        assert_eq!(reads(&app.absorb(AppEvent::RefreshDone)), vec![cwd]);
    }

    #[test]
    fn live_rows_show_their_directory_and_finished_ones_do_not() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = PathBuf::from("/srv/proj");
        let mut app = live_and_stopped(&dir, &cwd);
        app.workspaces_due(std::time::Instant::now());
        app.workspaces.apply_read(&cwd, Ok(Some(workspace("feat"))), FAST);
        for id in ["a", "b"] {
            let v = app.view_of(&SessionKey::new(Provider::Claude, id)).unwrap();
            assert_eq!(v.changes_label(), "2 files +10 -3");
            assert_eq!(v.branch_or_worktree().as_deref(), Some("feat"));
        }
        let stopped = app.view_of(&SessionKey::new(Provider::Claude, "c")).unwrap();
        assert_eq!(stopped.changes_label(), "");
    }

    /// The lookups each event asks for.
    fn lookups(effects: &[Effect]) -> Vec<inferred::Lookup> {
        effects
            .iter()
            .flat_map(|e| match e {
                Effect::LookUpPrs(l) => l.clone(),
                _ => Vec::new(),
            })
            .collect()
    }

    #[test]
    fn a_live_branch_is_looked_up_once_read_and_its_pr_shown_as_a_guess() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = PathBuf::from("/srv/proj");
        let mut app = live_and_stopped(&dir, &cwd);
        app.gh = true;
        // No branch read yet: nothing to look up.
        assert!(lookups(&app.absorb(AppEvent::RefreshDone)).is_empty());
        let asked = lookups(&app.absorb(AppEvent::WorkspaceRead {
            cwd: cwd.clone(),
            git: Ok(Some(workspace("feat"))),
            took: FAST,
        }));
        // The two live rows, not the stopped one.
        let ids: Vec<_> = asked.iter().map(|l| l.key.native_session_id.as_str()).collect();
        assert_eq!(ids, ["a", "b"]);
        assert!(asked.iter().all(|l| l.branch == "feat" && l.cwd == cwd));
        let a = SessionKey::new(Provider::Claude, "a");
        let pr = crate::model::Link::from_url(
            "https://github.com/o/r/pull/12",
            crate::model::LinkSource::Inferred,
        )
        .unwrap();
        app.absorb(AppEvent::PrsLooked {
            key: a.clone(),
            branch: "feat".into(),
            result: Ok(Some(pr)),
        });
        let labels: Vec<String> = app
            .view_of(&a)
            .unwrap()
            .links()
            .iter()
            .map(|l| l.short_label())
            .collect();
        assert_eq!(labels, ["PR #12?"]);
        // Still under way for "b"; found for "a": nothing more to ask.
        assert!(lookups(&app.absorb(AppEvent::RefreshDone)).is_empty());
        // Without gh, nothing is ever asked.
        let mut app = live_and_stopped(&dir, &cwd);
        app.workspaces_due(std::time::Instant::now());
        app.workspaces.apply_read(&cwd, Ok(Some(workspace("feat"))), FAST);
        assert!(lookups(&app.absorb(AppEvent::RefreshDone)).is_empty());
    }

    // ----- telling the user a session waits on them --------------------

    /// What the terminal is told after a listing with these states.
    fn listed(app: &mut App, states: &[(&str, RuntimeState)]) -> Vec<String> {
        let sessions = states.iter().map(|(id, st)| at("/srv/p", id, *st)).collect();
        app.absorb(AppEvent::Discovered {
            provider: Provider::Claude,
            result: Ok(discovery(sessions, true)),
        })
        .into_iter()
        .filter_map(|e| match e {
            Effect::Notify(text) => Some(text),
            _ => None,
        })
        .collect()
    }

    #[test]
    fn a_session_that_starts_waiting_is_news_once() {
        use RuntimeState::*;
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with(&dir, vec![]);
        // Waiting when first seen: the list already shows it.
        assert!(listed(&mut app, &[("a", Running), ("b", WaitingInput)]).is_empty());
        assert_eq!(
            listed(&mut app, &[("a", WaitingApproval), ("b", WaitingInput)]),
            ["agnt: a needs you"]
        );
        assert!(listed(&mut app, &[("a", WaitingApproval), ("b", WaitingInput)]).is_empty());
        // A state nobody could read says nothing either way.
        assert!(listed(&mut app, &[("a", Unknown), ("b", Idle)]).is_empty());
        assert_eq!(
            listed(&mut app, &[("a", WaitingInput), ("b", WaitingInput)]),
            ["agnt: b needs you"]
        );
        // Several at once make one notice.
        listed(&mut app, &[("a", Running), ("b", Running)]);
        assert_eq!(
            listed(&mut app, &[("a", WaitingInput), ("b", WaitingApproval)]),
            ["agnt: 2 sessions need you"]
        );
    }

    #[test]
    fn hidden_sessions_and_the_one_just_attached_are_not_news() {
        use RuntimeState::*;
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with(&dir, vec![]);
        listed(&mut app, &[("a", Running), ("b", Running)]);
        let b = SessionKey::new(Provider::Claude, "b");
        app.metas
            .entry(b.clone())
            .or_insert_with(|| SessionMeta::new(b.clone()))
            .hidden_at = Some(Utc::now());
        // The user attaches to a; it waits on them when they come back.
        app.forget_waiting(&SessionKey::new(Provider::Claude, "a"));
        assert!(listed(&mut app, &[("a", WaitingInput), ("b", WaitingInput)]).is_empty());
    }

    #[test]
    fn a_notice_cannot_carry_escape_sequences() {
        let title = "evil\x1b]0;owned\x07\u{9c}\x1b[2J";
        assert_eq!(
            notice_sequence(&format!("agnt: {title} needs you")),
            "\x1b]9;agnt: evil]0;owned[2J needs you\x07\x07"
        );
    }

    // ----- permission requests from the sessions' hooks ----------------

    fn ask(id: u64, session: &str) -> (Pending, tokio::sync::oneshot::Receiver<Answer>) {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let request = approval::Request {
            provider: Provider::Claude,
            session_id: session.into(),
            tool_name: "Bash".into(),
            tool_input: serde_json::json!({ "command": "rm -rf build" }),
        };
        (Pending::new(id, request, tx, None), rx)
    }

    fn asked(app: &mut App, id: u64, session: &str) -> (Vec<Effect>, tokio::sync::oneshot::Receiver<Answer>) {
        let (p, rx) = ask(id, session);
        (app.absorb(AppEvent::Approval(approval::Event::Asked(p))), rx)
    }

    fn select(app: &mut App, id: &str) {
        app.selected = Some(SessionKey::new(Provider::Claude, id));
    }

    /// As if the dialog for `id` had been on a large screen for a while.
    fn shown(app: &mut App, _id: u64) {
        app.approval_opened = Instant::now().checked_sub(APPROVAL_SETTLE);
        app.screen = ratatui::layout::Rect::new(0, 0, 120, 40);
    }

    #[test]
    fn a_request_nobody_opens_goes_back_to_its_session() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with(
            &dir,
            vec![
                session(Provider::Claude, "a", RuntimeState::Running),
                session(Provider::Claude, "b", RuntimeState::Running),
            ],
        );
        let long_ago = Instant::now() - APPROVAL_UNOPENED;
        let (mut stale, mut stale_rx) = ask(1, "a");
        stale.asked = long_ago;
        app.absorb(AppEvent::Approval(approval::Event::Asked(stale)));
        let (_, mut open_rx) = asked(&mut app, 2, "b");
        let (_, mut fresh_rx) = asked(&mut app, 3, "b");
        for p in app.approvals.iter_mut().filter(|p| p.id != 3) {
            p.give_back_at = Some(Instant::now());
        }
        // The one on screen is being read, so it stays.
        select(&mut app, "b");
        app.handle_key(code(KeyCode::Enter));
        assert_eq!(app.mode, Mode::Approval { id: 2 });
        assert!(app.next_give_back().is_some_and(|at| at <= Instant::now()));

        app.give_back_due();
        assert_eq!(stale_rx.try_recv(), Ok(Answer::Pass));
        assert!(open_rx.try_recv().is_err());
        assert!(fresh_rx.try_recv().is_err());
        assert!(app.notice.as_deref().is_some_and(|n| n.contains("nobody opened")));
        assert!(app.next_give_back().is_some_and(|at| at > Instant::now()));

        // Its age is how long it has waited.
        let age = app
            .view_of(&SessionKey::new(Provider::Claude, "b"))
            .unwrap()
            .session
            .runtime;
        assert!(format!("{age:?}").contains("WaitingApproval"));

        // Left open while nobody answers, it goes back too, and says so.
        for p in app.approvals.iter_mut() {
            p.give_back_at = Some(Instant::now());
        }
        app.give_back_due();
        assert_eq!(open_rx.try_recv(), Ok(Answer::Pass));
        assert!(matches!(&app.mode, Mode::Message(m) if m.contains("after 90 s open")));
    }

    #[test]
    fn no_request_is_held_longer_than_the_most() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with(&dir, vec![session(Provider::Claude, "a", RuntimeState::Running)]);
        select(&mut app, "a");
        let (mut p, _rx) = ask(1, "a");
        p.asked = Instant::now() - APPROVAL_HOLD_MAX + Duration::from_secs(5);
        app.absorb(AppEvent::Approval(approval::Event::Asked(p)));
        // Opening and closing it again does not keep it longer.
        for _ in 0..3 {
            app.handle_key(code(KeyCode::Enter));
            app.handle_key(code(KeyCode::Esc));
        }
        app.handle_key(code(KeyCode::Enter));
        assert!(
            app.next_give_back()
                .is_some_and(|at| at <= Instant::now() + Duration::from_secs(5))
        );
    }

    #[test]
    fn a_request_given_back_unseen_is_news_again() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with(&dir, vec![session(Provider::Claude, "a", RuntimeState::Running)]);
        let _ = asked(&mut app, 1, "a");
        app.handle_event(Event::FocusLost);
        assert_eq!(
            app.waiting.get(&SessionKey::new(Provider::Claude, "a")),
            Some(&false)
        );
    }

    #[test]
    fn without_focus_reports_requests_stay_in_their_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with(&dir, vec![session(Provider::Claude, "a", RuntimeState::Running)]);
        app.without_focus_reports();
        assert!(!app.takes_requests());
        assert!(app.notice.as_deref().is_some_and(|n| n.contains("focus-events")));
        // A report after all: it does tell.
        app.handle_event(Event::FocusGained);
        assert!(app.takes_requests());
    }

    #[test]
    fn a_resize_asks_again_whether_the_request_fits() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with(&dir, vec![session(Provider::Claude, "a", RuntimeState::Running)]);
        select(&mut app, "a");
        let (_, mut rx) = asked(&mut app, 1, "a");
        app.handle_key(code(KeyCode::Enter));
        shown(&mut app, 1);
        app.handle_event(Event::Resize(80, 6));
        app.handle_key(key('y'));
        assert!(rx.try_recv().is_err());
        assert_eq!(app.mode, Mode::Approval { id: 1 });
    }

    #[test]
    fn a_request_shows_as_waiting_and_is_news() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with(&dir, vec![session(Provider::Claude, "a", RuntimeState::Running)]);
        let key = SessionKey::new(Provider::Claude, "a");
        let before = app.view_of(&key).unwrap().state();
        let (effects, _rx) = asked(&mut app, 1, "a");
        // The tool, but not the command: notifications outlive the terminal.
        assert!(
            matches!(effects.as_slice(), [Effect::Notify(t)] if t.ends_with("asks to use Bash") && !t.contains("rm")),
            "{effects:?}"
        );
        assert_eq!(app.view_of(&key).unwrap().state(), RuntimeState::WaitingApproval);
        app.handle_app_event(AppEvent::Approval(approval::Event::Withdrawn(1)));
        assert_eq!(app.view_of(&key).unwrap().state(), before);
    }

    #[test]
    fn y_allows_n_denies_and_enter_answers_in_the_session() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with(&dir, vec![session(Provider::Claude, "a", RuntimeState::Running)]);
        select(&mut app, "a");

        let (_, mut rx) = asked(&mut app, 1, "a");
        assert!(app.handle_key(code(KeyCode::Enter)).is_empty());
        assert_eq!(app.mode, Mode::Approval { id: 1 });
        // A held Enter does what Enter on the row did before: attach, where
        // the session asks again itself.
        assert_eq!(
            app.handle_key(code(KeyCode::Enter)),
            vec![Effect::Attach(SessionKey::new(Provider::Claude, "a"))]
        );
        assert_eq!(rx.try_recv(), Ok(Answer::Pass));

        let (_, mut rx) = asked(&mut app, 2, "a");
        app.handle_key(code(KeyCode::Enter));
        shown(&mut app, 2);
        app.handle_key(key('y'));
        assert_eq!(rx.try_recv(), Ok(Answer::Allow));
        assert_eq!(app.mode, Mode::Normal);

        let (_, mut rx) = asked(&mut app, 3, "a");
        app.handle_key(code(KeyCode::Enter));
        shown(&mut app, 3);
        app.handle_key(key('n'));
        assert_eq!(rx.try_recv(), Ok(Answer::Deny));
        assert!(
            app.approval_for(&SessionKey::new(Provider::Claude, "a"))
                .is_none()
        );
    }

    #[test]
    fn what_was_not_shown_whole_cannot_be_allowed() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with(&dir, vec![session(Provider::Claude, "a", RuntimeState::Running)]);
        select(&mut app, "a");
        let (_, mut rx) = asked(&mut app, 1, "a");
        app.handle_key(code(KeyCode::Enter));
        shown(&mut app, 1);
        app.screen = ratatui::layout::Rect::new(0, 0, 80, 6);
        app.handle_key(key('y'));
        assert_eq!(app.mode, Mode::Approval { id: 1 });
        assert!(rx.try_recv().is_err());
        assert!(app.notice.as_deref().is_some_and(|n| n.contains("did not fit")));
        // Denying needs no reading.
        app.handle_key(key('n'));
        assert_eq!(rx.try_recv(), Ok(Answer::Deny));
    }

    #[test]
    fn keys_typed_as_the_dialog_opens_do_not_answer_it() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with(&dir, vec![session(Provider::Claude, "a", RuntimeState::Running)]);
        select(&mut app, "a");
        let (_, mut rx) = asked(&mut app, 1, "a");
        app.handle_key(code(KeyCode::Enter));
        app.screen = ratatui::layout::Rect::new(0, 0, 120, 40);
        app.handle_key(key('y'));
        app.handle_key(key('n'));
        assert_eq!(app.mode, Mode::Approval { id: 1 });
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn a_request_whose_hook_has_gone_is_not_shown() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with(&dir, vec![session(Provider::Claude, "a", RuntimeState::Running)]);
        let key = SessionKey::new(Provider::Claude, "a");
        let (p, rx) = ask(1, "a");
        drop(rx);
        let effects = app.absorb(AppEvent::Approval(approval::Event::Asked(p)));
        assert!(effects.is_empty());
        assert!(app.approval_for(&key).is_none());

        // Gone after it was taken: the listener says so.
        let (_, rx) = asked(&mut app, 2, "a");
        assert!(app.approval_for(&key).is_some());
        drop(rx);
        app.absorb(AppEvent::Approval(approval::Event::Withdrawn(2)));
        assert!(app.approval_for(&key).is_none());
    }

    #[test]
    fn turning_to_another_terminal_gives_requests_back() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with(&dir, vec![session(Provider::Claude, "a", RuntimeState::Running)]);
        select(&mut app, "a");
        let (_, mut held) = asked(&mut app, 1, "a");
        app.handle_key(code(KeyCode::Enter));
        app.handle_event(Event::FocusLost);
        assert_eq!(held.try_recv(), Ok(Answer::Pass));
        assert!(app.notice.as_deref().is_some_and(|n| n.contains("went back")));
        assert_eq!(app.mode, Mode::Normal);
        // The listener passes new ones back itself until focus returns.
        assert!(!app.takes_requests());
        app.handle_event(Event::FocusGained);
        assert!(app.takes_requests());
        let (_, mut back) = asked(&mut app, 3, "a");
        assert!(back.try_recv().is_err());
    }

    #[test]
    fn enter_on_a_codex_request_leaves_it_to_codex_where_it_runs() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with(&dir, vec![session(Provider::Codex, "c", RuntimeState::Running)]);
        app.selected = Some(SessionKey::new(Provider::Codex, "c"));
        let (tx, mut rx) = tokio::sync::oneshot::channel();
        let request = approval::Request {
            provider: Provider::Codex,
            session_id: "c".into(),
            tool_name: "exec".into(),
            tool_input: serde_json::json!({ "command": ["ls"] }),
        };
        app.absorb(AppEvent::Approval(approval::Event::Asked(Pending::new(
            1, request, tx, None,
        ))));
        app.handle_key(code(KeyCode::Enter));
        assert_eq!(app.mode, Mode::Approval { id: 1 });
        assert!(app.handle_key(code(KeyCode::Enter)).is_empty());
        assert_eq!(rx.try_recv(), Ok(Answer::Pass));
        assert!(
            matches!(&app.mode, Mode::Message(m) if m.contains("where it runs") || m.contains("runs in"))
        );
    }

    #[test]
    fn an_answer_the_session_no_longer_waits_for_is_said() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with(&dir, vec![session(Provider::Claude, "a", RuntimeState::Running)]);
        select(&mut app, "a");
        let (_, rx) = asked(&mut app, 1, "a");
        app.handle_key(code(KeyCode::Enter));
        shown(&mut app, 1);
        drop(rx);
        app.handle_key(key('n'));
        assert_eq!(app.mode, Mode::Message(STOPPED_WAITING.into()));
    }

    #[test]
    fn esc_and_other_keys_leave_the_request_open() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with(&dir, vec![session(Provider::Claude, "a", RuntimeState::Running)]);
        select(&mut app, "a");
        let (_, mut rx) = asked(&mut app, 1, "a");
        app.handle_key(code(KeyCode::Enter));
        shown(&mut app, 1);
        app.handle_key(key('x'));
        app.handle_key(ctrl('y'));
        assert_eq!(app.mode, Mode::Approval { id: 1 });
        app.handle_key(code(KeyCode::Esc));
        assert_eq!(app.mode, Mode::Normal);
        assert!(app.notice.as_deref().is_some_and(|n| n.contains("still waiting")));
        // Left for later, it waits as long again.
        assert!(
            app.next_give_back()
                .is_some_and(|at| at > Instant::now() + APPROVAL_UNOPENED / 2)
        );
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn requests_from_sessions_not_on_the_list_go_back_to_the_tool() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with(&dir, vec![session(Provider::Claude, "a", RuntimeState::Running)]);
        let key = SessionKey::new(Provider::Claude, "a");
        app.store
            .update(|m| m.entry(&key).hidden_at = Some(Utc::now()))
            .unwrap();
        app = App::load(&Paths::at(dir.path()));
        let (effects, mut rx) = asked(&mut app, 1, "a");
        assert_eq!(rx.try_recv(), Ok(Answer::Pass), "hidden");
        assert!(effects.is_empty());
        let (_, mut rx) = asked(&mut app, 2, "unknown");
        assert_eq!(rx.try_recv(), Ok(Answer::Pass), "unknown");
    }

    #[test]
    fn handing_the_terminal_over_passes_every_request_back() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with(
            &dir,
            vec![
                session(Provider::Claude, "a", RuntimeState::Running),
                session(Provider::Claude, "b", RuntimeState::Running),
            ],
        );
        select(&mut app, "a");
        let (_, mut a) = asked(&mut app, 1, "a");
        let (_, mut b) = asked(&mut app, 2, "b");
        app.handle_key(code(KeyCode::Enter));
        app.release_approvals(None);
        assert_eq!((a.try_recv(), b.try_recv()), (Ok(Answer::Pass), Ok(Answer::Pass)));
        assert_eq!(app.mode, Mode::Normal);
    }

    #[test]
    fn a_withdrawn_request_closes_its_dialog() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with(&dir, vec![session(Provider::Claude, "a", RuntimeState::Running)]);
        select(&mut app, "a");
        let (_, _rx) = asked(&mut app, 1, "a");
        app.handle_key(code(KeyCode::Enter));
        app.handle_app_event(AppEvent::Approval(approval::Event::Withdrawn(1)));
        assert!(matches!(app.mode, Mode::Message(_)));
        // y now types nothing and answers nothing.
        app.handle_key(key('y'));
        assert_eq!(app.mode, Mode::Normal);
    }
}
