//! In-memory state and the single event loop. Every UI state change goes
//! through `App`; provider calls run in background tasks and come back as
//! `AppEvent`s, so drawing never waits on I/O. Metadata writes are local
//! file operations and happen inline.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::{DateTime, Utc};
use crossterm::event::{
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use tokio::sync::mpsc;
use tokio::task::JoinSet;

use crate::model::{
    Link, LinkSource, Origin, Provider, Runtime, RuntimeState, Session, SessionKey, SessionMeta, SessionView,
    View, session::sort_views,
};
use crate::providers::{
    Adapter, AdapterError, AttachPlan, Discovery, RuntimeUpdate, StartOutcome, StartRequest, StopResult,
};
use crate::shell::{self, PtyShell};
use crate::storage::{self, CacheStore, MetadataStore, Paths};
use crate::terminal::{self, InputGate, TerminalGuard};
use crate::transcript::Turn;
use crate::ui;

/// Results of background work, delivered to the event loop.
#[derive(Debug)]
pub enum AppEvent {
    Discovered {
        provider: Provider,
        result: Result<Discovery, AdapterError>,
    },
    Observed {
        provider: Provider,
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
    Stopped {
        key: SessionKey,
        then_hide: bool,
        result: Result<StopResult, AdapterError>,
    },
    Deleted {
        key: SessionKey,
        result: Result<(), AdapterError>,
    },
    /// The embedded shell wrote to its screen. Carries nothing: the screen
    /// itself lives behind the shell's own lock, and this only says "redraw".
    ShellDrew,
}

/// How many turns the conversation panel keeps; more than fit on screen.
const CONVERSATION_TURNS: usize = 40;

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
    LinkInput {
        key: SessionKey,
        buffer: String,
    },
    /// `live` decides whether "stop first" is offered.
    HideDialog {
        key: SessionKey,
        live: bool,
    },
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
    /// Ctrl+X on a row: every operation on one session, behind one key.
    RowMenu {
        key: SessionKey,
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
    Stop {
        key: SessionKey,
        then_hide: bool,
    },
    Delete(SessionKey),
    Start {
        provider: Provider,
        request: StartRequest,
    },
    /// Start the embedded shell, sized to the text area it goes in.
    StartShell,
    /// Give the terminal to a command, then refresh. Used when a provider can
    /// only start interactively.
    RunPlan(Box<AttachPlan>),
    Quit,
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
    /// Why the shell could not be started, if it could not.
    pub notice: Option<String>,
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
            cache_saved_at,
            should_quit: false,
            preview_requested: BTreeSet::new(),
            conversations: BTreeMap::new(),
            conversation_asked: None,
            draft: NewSession::new(Provider::Claude),
            input_mode: InputMode::default(),
            shell_cwd: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            pty: None,
            last_cwd_poll: None,
            list_hits: Default::default(),
            notice: None,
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
        self.sessions
            .values()
            .map(|s| SessionView {
                session: s.clone(),
                meta: self
                    .metas
                    .get(&s.key)
                    .cloned()
                    .unwrap_or_else(|| SessionMeta::new(s.key.clone())),
            })
            .collect()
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

    pub fn selected_view(&self) -> Option<SessionView> {
        self.view_of(self.selected.as_ref()?)
    }

    pub fn view_of(&self, key: &SessionKey) -> Option<SessionView> {
        let session = self.sessions.get(key)?;
        Some(SessionView {
            session: session.clone(),
            meta: self.meta_for(key),
        })
    }

    /// Keep the selection on the same key when rows change; fall back to the
    /// first row when it disappeared.
    fn ensure_selection(&mut self) {
        let keys = self.session_keys_in_order();
        if let Some(sel) = &self.selected
            && keys.contains(sel)
        {
            return;
        }
        self.selected = keys.first().cloned();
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

    // ----- metadata edits -------------------------------------------------

    fn edit_meta(&mut self, key: &SessionKey, f: impl FnOnce(&mut SessionMeta)) -> Result<(), String> {
        if let Some(err) = &self.metadata_error {
            return Err(format!("cannot edit metadata: {err}"));
        }
        let meta = self
            .store
            .update(|file| {
                let entry = file.entry(key);
                f(entry);
                entry.clone()
            })
            .map_err(|e| e.to_string())?;
        self.metas.insert(key.clone(), meta);
        Ok(())
    }

    pub fn hide(&mut self, key: &SessionKey) -> Result<(), String> {
        let now = Utc::now();
        self.edit_meta(key, |m| m.hidden_at = Some(now))?;
        self.ensure_selection();
        Ok(())
    }

    pub fn restore(&mut self, key: &SessionKey) -> Result<(), String> {
        self.edit_meta(key, |m| m.hidden_at = None)?;
        self.ensure_selection();
        Ok(())
    }

    /// The provider deleted the session: forget it, and what agnt kept about it.
    pub fn apply_deleted(&mut self, key: SessionKey, result: Result<(), AdapterError>) {
        match result {
            Ok(()) => {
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

    pub fn cycle_workflow(&mut self, key: &SessionKey) -> Result<(), String> {
        self.edit_meta(key, |m| m.workflow = m.workflow.next())?;
        self.ensure_selection();
        Ok(())
    }

    pub fn add_link(&mut self, key: &SessionKey, url: &str) -> Result<Link, String> {
        let link = Link::from_url(url, LinkSource::Manual).map_err(|e| e.to_string())?;
        let stored = link.clone();
        self.edit_meta(key, move |m| m.upsert_link(stored))?;
        Ok(link)
    }

    // ----- provider results -----------------------------------------------

    pub fn apply_discovery(&mut self, provider: Provider, result: Result<Discovery, AdapterError>) {
        let now = Utc::now();
        match result {
            Ok(d) => {
                let found: BTreeSet<SessionKey> = d.sessions.iter().map(|s| s.key.clone()).collect();
                for s in d.sessions {
                    self.sessions.insert(s.key.clone(), s);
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
        self.ensure_selection();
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

    /// Apply state updates, ignoring any older than the current observation.
    pub fn apply_updates(&mut self, provider: Provider, result: Result<Vec<RuntimeUpdate>, AdapterError>) {
        match result {
            Ok(updates) => {
                for u in updates {
                    if let Some(s) = self.sessions.get_mut(&u.key)
                        && !is_older(&u.runtime, &s.runtime)
                    {
                        s.runtime = u.runtime;
                    }
                }
            }
            Err(e) if e.is_unsupported() => {}
            Err(e) => {
                for s in self.sessions.values_mut().filter(|s| s.key.provider == provider) {
                    s.runtime.mark_stale(format!("state update failed: {e}"));
                }
                self.provider_status.insert(
                    provider,
                    ProviderStatus {
                        ok: false,
                        note: e.to_string(),
                        at: Utc::now(),
                    },
                );
            }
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

    pub fn apply_stopped(
        &mut self,
        key: SessionKey,
        then_hide: bool,
        result: Result<StopResult, AdapterError>,
    ) {
        match result {
            Ok(StopResult::Confirmed) => {
                if let Some(s) = self.sessions.get_mut(&key) {
                    s.runtime = Runtime::observed(RuntimeState::Stopped, "stop confirmed", Utc::now());
                }
                if then_hide && let Err(e) = self.hide(&key) {
                    self.mode = Mode::Message(e);
                }
            }
            Ok(StopResult::Requested { note }) => {
                // Not confirmed: never hide silently.
                self.mode = Mode::Message(format!("stop requested, not yet confirmed: {note}"));
            }
            Err(e) => {
                self.mode = Mode::Message(format!("cannot stop: {e}"));
            }
        }
        self.ensure_selection();
    }

    /// Claim the refresh slot. Returns false when a refresh is already in
    /// flight, in which case another is queued to run after it, so a request
    /// made mid-refresh is answered by a listing taken after the request.
    pub fn begin_refresh(&mut self) -> bool {
        if self.refreshing {
            self.refresh_queued = true;
            return false;
        }
        self.refreshing = true;
        self.refresh_started_at = Some(Utc::now());
        true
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

    /// The selected session's key, once each time the selection changes to it.
    pub fn take_conversation_request(&mut self) -> Option<SessionKey> {
        let key = self.selected.clone()?;
        if self.conversation_asked.as_ref() == Some(&key) {
            return None;
        }
        self.conversation_asked = Some(key.clone());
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
            format!(
                "agnt started {managed} session(s). Whether the runtime keeps them alive is undecided until P0 (docs/design.md §7)."
            )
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
            _ => Vec::new(),
        }
    }

    /// A click selects the session under it; the wheel moves the selection.
    /// Only while the list is in front: a dialog keeps the mouse off the
    /// rows behind it.
    pub fn handle_mouse(&mut self, mouse: MouseEvent) {
        if self.mode != Mode::Normal {
            return;
        }
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                let hit = self
                    .list_hits
                    .borrow()
                    .iter()
                    .find(|h| {
                        h.area
                            .contains(ratatui::layout::Position::new(mouse.column, mouse.row))
                    })
                    .map(|h| h.key.clone());
                if let Some(key) = hit {
                    self.selected = Some(key);
                }
            }
            MouseEventKind::ScrollDown => self.move_selection(1),
            MouseEventKind::ScrollUp => self.move_selection(-1),
            _ => {}
        }
    }

    /// Pasted text goes, whole, wherever typing would have gone. It is never
    /// read as keys, so a line break in it does not start a session.
    pub fn handle_paste(&mut self, text: &str) {
        // Fields that hold one line take the paste as one line.
        let one_line = || text.split(['\r', '\n']).collect::<Vec<_>>().join(" ");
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
            Mode::LinkInput { buffer, .. } => buffer.push_str(one_line().trim()),
            _ => {}
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> Vec<Effect> {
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
            Mode::LinkInput {
                key: target,
                mut buffer,
            } => match key.code {
                KeyCode::Esc => {
                    self.mode = Mode::Normal;
                    Vec::new()
                }
                KeyCode::Enter => {
                    self.mode = match self.add_link(&target, &buffer) {
                        Ok(_) => Mode::Normal,
                        Err(e) => Mode::Message(e),
                    };
                    Vec::new()
                }
                KeyCode::Backspace => {
                    buffer.pop();
                    self.mode = Mode::LinkInput { key: target, buffer };
                    Vec::new()
                }
                KeyCode::Char(c) if !ctrl => {
                    buffer.push(c);
                    self.mode = Mode::LinkInput { key: target, buffer };
                    Vec::new()
                }
                _ => Vec::new(),
            },
            // Every dialog confirms with Enter and backs out with Esc. A second
            // choice, where there is one, is its first letter.
            Mode::HideDialog { key: target, live } => match (key.code, live) {
                (KeyCode::Esc, _) => {
                    self.mode = Mode::Normal;
                    Vec::new()
                }
                (KeyCode::Enter, _) => {
                    self.mode = match self.hide(&target) {
                        Ok(()) => Mode::Normal,
                        Err(e) => Mode::Message(e),
                    };
                    Vec::new()
                }
                (KeyCode::Char('s'), true) => {
                    self.mode = Mode::Normal;
                    vec![Effect::Stop {
                        key: target,
                        then_hide: true,
                    }]
                }
                _ => Vec::new(),
            },
            Mode::DeleteDialog { key: target, .. } => match key.code {
                KeyCode::Enter => {
                    self.mode = Mode::Normal;
                    vec![Effect::Delete(target)]
                }
                KeyCode::Esc => {
                    self.mode = Mode::Normal;
                    Vec::new()
                }
                _ => Vec::new(),
            },
            Mode::ChooseAction { key: target } => match key.code {
                KeyCode::Enter => {
                    self.mode = Mode::Normal;
                    vec![Effect::Attach(target)]
                }
                KeyCode::Char('r') => {
                    self.mode = Mode::Normal;
                    vec![Effect::Resume(target)]
                }
                KeyCode::Esc => {
                    self.mode = Mode::Normal;
                    Vec::new()
                }
                _ => Vec::new(),
            },
            Mode::RowMenu { key: target } => {
                self.handle_row_menu(target, key.code);
                Vec::new()
            }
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
            Mode::LinkInput { .. } => {
                self.mode = Mode::Normal;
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

        // Shift+Tab swaps agnt's prompt for the user's shell and back. The
        // task text stays where it was, so a trip through the shell to find
        // the right directory never costs a half-typed task.
        if key.code == KeyCode::BackTab {
            self.input_mode = match self.input_mode {
                InputMode::Task => InputMode::Shell,
                InputMode::Shell => InputMode::Task,
            };
            if self.input_mode == InputMode::Shell {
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
            KeyCode::Backspace if !self.draft.buffer.is_empty() => self.draft.backspace(),
            KeyCode::Delete if !self.draft.buffer.is_empty() => self.draft.delete(),
            KeyCode::Left => self.draft.left(),
            KeyCode::Right => self.draft.right(),
            KeyCode::Home => self.draft.home(),
            KeyCode::Char('a') if ctrl => self.draft.home(),
            KeyCode::End => self.draft.end(),
            KeyCode::Char('e') if ctrl => self.draft.end(),
            KeyCode::Char('u') if ctrl => self.draft.clear(),
            KeyCode::Char('w') if ctrl => self.draft.delete_word(),
            KeyCode::Esc => self.draft.clear(),

            // Actions.
            KeyCode::Char('t') if ctrl => {
                self.view = self.view.next();
                self.ensure_selection();
            }
            KeyCode::Char('f') if ctrl => self.mode = Mode::Search,
            KeyCode::Char('r') if ctrl => return vec![Effect::Refresh],
            // One switch for everything folded away: stopped sessions,
            // saved history and hidden rows.
            KeyCode::Char('o') if ctrl => {
                let on = !(self.show_history && self.show_hidden);
                self.show_history = on;
                self.show_hidden = on;
                self.ensure_selection();
            }
            KeyCode::Char('x') if ctrl => {
                if let Some(k) = self.selected.clone() {
                    self.mode = Mode::RowMenu { key: k };
                }
            }

            // `?` is a shortcut only when it would otherwise start a sentence.
            KeyCode::Char('?') if self.draft.buffer.is_empty() => self.mode = Mode::Shortcuts,
            KeyCode::Char(c) if !ctrl => self.draft.insert(c),
            _ => {}
        }
        Vec::new()
    }

    /// A letter in the row menu. Classifying keeps the menu open, so the
    /// next press steps on to the next class; other keys are ignored.
    fn handle_row_menu(&mut self, target: SessionKey, code: KeyCode) {
        self.mode = Mode::Normal;
        let Some(v) = self.view_of(&target) else {
            return;
        };
        let live = v.state().is_live();
        match code {
            KeyCode::Char('h') if v.is_hidden() => {
                if let Err(e) = self.restore(&target) {
                    self.mode = Mode::Message(e);
                }
            }
            KeyCode::Char('h') => self.mode = Mode::HideDialog { key: target, live },
            KeyCode::Char('d') => self.mode = Mode::DeleteDialog { key: target, live },
            KeyCode::Char('c') => {
                self.mode = match self.cycle_workflow(&target) {
                    Ok(()) => Mode::RowMenu { key: target },
                    Err(e) => Mode::Message(e),
                };
            }
            KeyCode::Char('l') => {
                self.mode = Mode::LinkInput {
                    key: target,
                    buffer: String::new(),
                }
            }
            KeyCode::Esc => {}
            _ => self.mode = Mode::RowMenu { key: target },
        }
    }

    /// Enter on a row: attach when it is running, resume when it has stopped,
    /// and ask when the state does not decide.
    fn open_selected(&mut self) -> Vec<Effect> {
        let Some(v) = self.selected_view() else {
            return Vec::new();
        };
        let k = v.session.key.clone();
        match v.state() {
            s if s.is_live() => vec![Effect::Attach(k)],
            RuntimeState::Stopped => vec![Effect::Resume(k)],
            _ => {
                self.mode = Mode::ChooseAction { key: k };
                Vec::new()
            }
        }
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
            return vec![Effect::RunPlan(Box::new(plan))];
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
        self.handle_app_event(event);
        if started || (done && std::mem::take(&mut self.refresh_queued)) {
            return vec![Effect::Refresh];
        }
        Vec::new()
    }

    pub fn handle_app_event(&mut self, event: AppEvent) {
        match event {
            AppEvent::Discovered { provider, result } => {
                self.apply_discovery(provider, result);
                let _ = self.save_cache();
            }
            AppEvent::Observed { provider, result } => self.apply_updates(provider, result),
            AppEvent::RefreshDone => {
                self.refreshing = false;
                self.refresh_started_at = None;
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
                // A failed read leaves the panel empty, as for a missing file.
                self.conversations.insert(key, result.unwrap_or_default());
            }
            AppEvent::Started {
                provider,
                cwd,
                result,
            } => self.apply_started(provider, cwd, result),
            AppEvent::Stopped {
                key,
                then_hide,
                result,
            } => self.apply_stopped(key, then_hide, result),
            AppEvent::Deleted { key, result } => self.apply_deleted(key, result),
            // The shell drew; the next frame picks the screen up.
            AppEvent::ShellDrew => {}
        }
    }
}

fn is_older(candidate: &Runtime, current: &Runtime) -> bool {
    match (candidate.observed_at, current.observed_at) {
        (Some(new), Some(cur)) => new < cur,
        _ => false,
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

fn spawn_refresh(app: &mut App, adapters: &[Arc<dyn Adapter>], tx: mpsc::Sender<AppEvent>) {
    if !app.begin_refresh() {
        return;
    }
    let keys_by_provider: BTreeMap<Provider, Vec<SessionKey>> =
        app.sessions.keys().fold(BTreeMap::new(), |mut m, k| {
            m.entry(k.provider).or_default().push(k.clone());
            m
        });
    let adapters: Vec<Arc<dyn Adapter>> = adapters.to_vec();
    tokio::spawn(async move {
        let mut set = JoinSet::new();
        for adapter in adapters {
            let tx = tx.clone();
            let keys = keys_by_provider
                .get(&adapter.provider())
                .cloned()
                .unwrap_or_default();
            set.spawn(async move {
                let provider = adapter.provider();
                let result = adapter.discover().await;
                let _ = tx.send(AppEvent::Discovered { provider, result }).await;
                if !keys.is_empty() {
                    let result = adapter.observe(&keys).await;
                    let _ = tx.send(AppEvent::Observed { provider, result }).await;
                }
            });
        }
        while set.join_next().await.is_some() {}
        let _ = tx.send(AppEvent::RefreshDone).await;
    });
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

    // A started session can take a moment to show up in its provider's
    // listing; until it does, keep asking rather than leave it at Starting.
    let mut starting_poll = tokio::time::interval(STARTING_POLL);
    starting_poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    let mut effects: Vec<Effect> = Vec::new();
    loop {
        // Both of these are properties of the frame about to be drawn: the
        // text area is sized by the window, and a shell the user typed `exit`
        // into must not be drawn as if it were still there.
        app.poll_shell_cwd();
        app.reap_shell();
        let (rows, cols) = ui::shell_area_size(guard.terminal().size()?.into());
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

        tokio::select! {
            Some(ev) = in_rx.recv() => {
                effects.extend(app.handle_event(ev));
                while let Ok(ev) = in_rx.try_recv() {
                    effects.extend(app.handle_event(ev));
                }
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
            else => break,
        }

        for effect in effects.drain(..) {
            match effect {
                Effect::Quit => app.should_quit = true,
                Effect::Refresh => spawn_refresh(&mut app, &adapters, ev_tx.clone()),
                // The effect decides between attach and resume. Re-deriving it
                // here from the row's state would ignore what the user picked
                // in the ChooseAction dialog.
                effect @ (Effect::Attach(_) | Effect::Resume(_)) => {
                    let (key, attaching) = match effect {
                        Effect::Attach(key) => (key, true),
                        Effect::Resume(key) => (key, false),
                        _ => unreachable!("outer pattern admits only these two"),
                    };
                    let Some(adapter) = adapter_for(&adapters, key.provider) else {
                        app.mode = Mode::Message(format!("no adapter for {}", key.provider.label()));
                        continue;
                    };
                    let plan = if attaching {
                        adapter.attach(&key).await
                    } else {
                        adapter.resume(&key).await
                    };
                    match plan {
                        Ok(plan) => {
                            if !plan.note.is_empty() {
                                app.mode = Mode::Message(plan.note.clone());
                            }
                            let status = terminal::handoff(&mut guard, &gate, &plan).await;
                            app.mode = match status {
                                Ok(s) if s.success() => {
                                    Mode::Message("Back in the list. Refreshing state.".into())
                                }
                                Ok(s) => Mode::Message(format!(
                                    "{} exited with {s}. Refreshing state.",
                                    plan.program.display()
                                )),
                                Err(e) => Mode::Message(format!("could not run it: {e}")),
                            };
                            spawn_refresh(&mut app, &adapters, ev_tx.clone());
                        }
                        Err(e) => app.mode = Mode::Message(e.to_string()),
                    }
                }
                Effect::Stop { key, then_hide } => {
                    spawn_adapter_call(&adapters, key.provider, &ev_tx, |a| async move {
                        let result = a.stop(&key).await;
                        AppEvent::Stopped {
                            key,
                            then_hide,
                            result,
                        }
                    });
                }
                Effect::Delete(key) => {
                    spawn_adapter_call(&adapters, key.provider, &ev_tx, |a| async move {
                        let result = a.delete(&key).await;
                        AppEvent::Deleted { key, result }
                    });
                }
                Effect::RunPlan(plan) => {
                    app.mode = Mode::Message(plan.note.clone());
                    let status = terminal::handoff(&mut guard, &gate, &plan).await;
                    app.mode = match status {
                        Ok(s) if s.success() => Mode::Message("Back in the list. Refreshing.".into()),
                        Ok(s) => Mode::Message(format!("{} exited with {s}.", plan.program.display())),
                        Err(e) => Mode::Message(format!("could not run it: {e}")),
                    };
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
    use crate::model::{Operation, View, WorkflowState};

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
        App::load(&paths)
    }

    fn discovery(sessions: Vec<Session>, complete: bool) -> Discovery {
        Discovery {
            sessions,
            scope_note: "test".into(),
            complete,
        }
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
        let mut app = app_with(&dir, vec![session(Provider::Codex, "a", RuntimeState::Idle)]);
        let k = SessionKey::new(Provider::Codex, "a");
        app.hide(&k).unwrap();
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
        assert_eq!(app.session_keys_in_order(), vec![k.clone()]);
        app.restore(&k).unwrap();
        app.show_hidden = false;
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
    fn older_observation_does_not_overwrite_newer() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with(&dir, vec![]);
        let now = Utc::now();
        let mut s = session(Provider::Codex, "a", RuntimeState::WaitingApproval);
        s.runtime.observed_at = Some(now);
        app.apply_discovery(Provider::Codex, Ok(discovery(vec![s], true)));
        let old = RuntimeUpdate {
            key: SessionKey::new(Provider::Codex, "a"),
            runtime: Runtime::observed(
                RuntimeState::Idle,
                "stale event",
                now - chrono::Duration::seconds(30),
            ),
        };
        app.apply_updates(Provider::Codex, Ok(vec![old]));
        assert_eq!(
            app.selected_view().unwrap().state(),
            RuntimeState::WaitingApproval
        );
    }

    #[test]
    fn workflow_cycles_and_persists() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with(&dir, vec![session(Provider::Claude, "a", RuntimeState::Idle)]);
        app.handle_key(ctrl('x'));
        app.handle_key(key('c'));
        assert_eq!(app.selected_view().unwrap().workflow(), WorkflowState::InProgress);
        // The menu stays open, so `c` again steps on.
        assert!(matches!(app.mode, Mode::RowMenu { .. }));
        app.handle_key(key('c'));
        assert_eq!(app.selected_view().unwrap().workflow(), WorkflowState::Review);
        app.handle_key(code(KeyCode::Esc));
        assert_eq!(app.mode, Mode::Normal);
        let reloaded = App::load(&Paths::at(dir.path()));
        assert_eq!(
            reloaded.selected_view().unwrap().workflow(),
            WorkflowState::Review
        );
    }

    /// Ctrl+X opens the row menu; each letter leads to its operation.
    #[test]
    fn row_menu_leads_to_each_operation() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with(&dir, vec![session(Provider::Claude, "a", RuntimeState::Idle)]);
        let k = SessionKey::new(Provider::Claude, "a");

        // Unknown letters neither act nor close the menu.
        app.handle_key(ctrl('x'));
        app.handle_key(key('z'));
        assert_eq!(app.mode, Mode::RowMenu { key: k.clone() });

        app.handle_key(key('l'));
        assert!(matches!(app.mode, Mode::LinkInput { .. }));
        app.handle_key(code(KeyCode::Esc));

        app.handle_key(ctrl('x'));
        app.handle_key(key('d'));
        assert!(matches!(app.mode, Mode::DeleteDialog { .. }));
        app.handle_key(code(KeyCode::Esc));

        // h hides through the dialog, and on a hidden row restores at once.
        app.handle_key(ctrl('x'));
        app.handle_key(key('h'));
        assert!(matches!(app.mode, Mode::HideDialog { .. }));
        app.handle_key(code(KeyCode::Enter));
        assert!(app.view_of(&k).unwrap().is_hidden());
        app.handle_key(ctrl('o'));
        app.selected = Some(k.clone());
        app.handle_key(ctrl('x'));
        app.handle_key(key('h'));
        assert_eq!(app.mode, Mode::Normal);
        assert!(!app.view_of(&k).unwrap().is_hidden());
        assert!(app.draft.buffer.is_empty());
    }

    #[test]
    fn corrupt_metadata_disables_editing_but_keeps_list() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(Paths::at(dir.path()).metadata_json(), b"{oops").unwrap();
        let mut app = app_with(&dir, vec![session(Provider::Claude, "a", RuntimeState::Idle)]);
        assert!(app.metadata_error.is_some());
        assert_eq!(app.session_keys_in_order().len(), 1);
        app.handle_key(ctrl('x'));
        app.handle_key(key('c'));
        assert!(matches!(app.mode, Mode::Message(ref m) if m.contains("cannot edit metadata")));
        assert_eq!(
            std::fs::read(Paths::at(dir.path()).metadata_json()).unwrap(),
            b"{oops"
        );
    }

    #[test]
    fn hide_dialog_offers_stop_only_for_live_rows() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with(&dir, vec![]);
        app.apply_discovery(
            Provider::Claude,
            Ok(discovery(
                vec![session(Provider::Claude, "live", RuntimeState::Running)],
                true,
            )),
        );
        app.handle_key(ctrl('x'));
        app.handle_key(key('h'));
        assert!(matches!(app.mode, Mode::HideDialog { live: true, .. }));
        // Other letters do nothing; 's' requests stop-then-hide.
        assert!(app.handle_key(key('y')).is_empty());
        assert!(matches!(app.mode, Mode::HideDialog { .. }));
        let effects = app.handle_key(key('s'));
        assert!(matches!(
            effects.as_slice(),
            [Effect::Stop { then_hide: true, .. }]
        ));
        assert!(!app.selected_view().unwrap().is_hidden());
    }

    #[test]
    fn delete_asks_and_enter_confirms() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with(&dir, vec![session(Provider::Codex, "a", RuntimeState::Stopped)]);
        app.show_history = true;
        app.ensure_selection();
        let k = SessionKey::new(Provider::Codex, "a");

        // Esc backs out; other keys are ignored.
        app.handle_key(ctrl('x'));
        app.handle_key(key('d'));
        assert_eq!(
            app.mode,
            Mode::DeleteDialog {
                key: k.clone(),
                live: false
            }
        );
        assert!(app.handle_key(key('q')).is_empty());
        assert!(matches!(app.mode, Mode::DeleteDialog { .. }));
        assert!(app.handle_key(code(KeyCode::Esc)).is_empty());
        assert_eq!(app.mode, Mode::Normal);

        app.handle_key(ctrl('x'));
        app.handle_key(key('d'));
        assert_eq!(
            app.handle_key(code(KeyCode::Enter)),
            vec![Effect::Delete(k.clone())]
        );
        assert_eq!(app.mode, Mode::Normal);

        // Delete and Backspace on an empty prompt no longer delete.
        app.handle_key(code(KeyCode::Backspace));
        app.handle_key(code(KeyCode::Delete));
        assert_eq!(app.mode, Mode::Normal);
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
        app.handle_key(ctrl('x'));
        app.handle_key(key('d'));
        assert_eq!(
            app.mode,
            Mode::DeleteDialog {
                key: k.clone(),
                live: true
            }
        );
        assert_eq!(
            app.handle_key(code(KeyCode::Enter)),
            vec![Effect::Delete(k.clone())]
        );

        // A stopped row is history, but it stays under the cursor.
        app.apply_stopped(k.clone(), false, Ok(StopResult::Confirmed));
        assert_eq!(app.selected, Some(k));
    }

    #[test]
    fn a_confirmed_delete_forgets_the_row_and_its_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with(&dir, vec![session(Provider::Codex, "a", RuntimeState::Stopped)]);
        let k = SessionKey::new(Provider::Codex, "a");
        app.add_link(&k, "https://github.com/o/r/pull/1").unwrap();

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
    fn unconfirmed_stop_does_not_hide() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with(&dir, vec![session(Provider::Claude, "a", RuntimeState::Running)]);
        let k = SessionKey::new(Provider::Claude, "a");
        app.apply_stopped(
            k.clone(),
            true,
            Ok(StopResult::Requested { note: "async".into() }),
        );
        assert!(!app.meta_for(&k).is_hidden());
        app.apply_stopped(
            k.clone(),
            true,
            Err(AdapterError::Unsupported {
                provider: Provider::Claude,
                operation: Operation::Stop,
                reason: "p0".into(),
            }),
        );
        assert!(!app.meta_for(&k).is_hidden());
        app.apply_stopped(k.clone(), true, Ok(StopResult::Confirmed));
        assert!(app.meta_for(&k).is_hidden());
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
    /// workflow grouping the design doc asks for, and comes back round.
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

        app.handle_key(ctrl('x'));
        assert!(matches!(app.mode, Mode::RowMenu { .. }));
        app.handle_key(code(KeyCode::Esc));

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
            [Effect::Refresh]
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
}
