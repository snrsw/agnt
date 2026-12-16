//! Ratatui rendering. Pure function of `App`; no I/O here.

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, List, ListItem, ListState, Paragraph, Wrap};
use unicode_width::UnicodeWidthStr;

use chrono::{DateTime, Utc};

use crate::app::{App, GroupHeader, InputMode, ListRow, Mode, RowHit};
use crate::transcript::{Role, Turn};
use std::collections::BTreeMap;

use crate::model::{RuntimeState, SessionView, TitleSource, View, WorkflowState, text};

mod markdown;

/// The palette. Named ANSI colours only, so the list wears whatever the
/// terminal is themed with instead of fighting it: amber on a light theme is
/// still amber on a dark one, and a user who tuned their sixteen colours gets
/// the list in those.
///
/// Colour is additive everywhere it appears. A state always has its glyph and
/// its word as well, so a monochrome terminal loses nothing but
/// the emphasis.
///
/// The prompt's bubbles are the one exception and carry `bubblesextra`'s own
/// hex colours, because the point of quoting a named theme is to look like
/// it. See [`Skin`].
mod theme {
    use ratatui::style::{Color, Modifier, Style};

    use crate::model::RuntimeState;

    /// The brand mark, the cursor bar, and the caret while typing.
    pub const ACCENT: Color = Color::Blue;
    /// PR and issue references, the colour the agent view gives them.
    pub const LINK: Color = Color::Magenta;

    pub fn accent() -> Style {
        Style::default().fg(ACCENT)
    }

    pub fn link() -> Style {
        Style::default().fg(LINK)
    }

    pub fn muted() -> Style {
        Style::default().add_modifier(Modifier::DIM)
    }

    /// Rules and borders sit behind the content, never in front of it.
    pub fn rule() -> Style {
        muted()
    }

    /// The colour a state wears, on its glyph and on its group heading.
    pub fn state(s: RuntimeState) -> Style {
        match s {
            RuntimeState::WaitingApproval | RuntimeState::WaitingInput => {
                Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD)
            }
            RuntimeState::Error => Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
            RuntimeState::Running | RuntimeState::Starting => Style::default().fg(Color::Green),
            RuntimeState::Idle => Style::default(),
            RuntimeState::Stopped | RuntimeState::Unknown => muted(),
        }
    }
}

/// Left margin for the header, the prompt and the footer. Two cells, which
/// is the width of the list's cursor gutter, so their text lines up with the
/// rows' glyphs instead of sitting flush against the terminal's edge.
const MARGIN: u16 = 2;

fn with_margin(area: Rect) -> Rect {
    Rect {
        x: area.x + MARGIN.min(area.width),
        width: area.width.saturating_sub(MARGIN),
        ..area
    }
}

/// The most rows of shell the text area will grow to.
///
/// A cap, not a height: the box is drawn as tall as the shell is actually
/// using, so an idle prompt is one line. This is where it stops growing —
/// enough for one command's output, after which the shell scrolls and the
/// tail is what stays. It is a prompt, not a terminal to live in; the list
/// above it is what the screen is for.
fn shell_rows_cap(total_rows: u16) -> u16 {
    (total_rows / 4).clamp(4, 12)
}

/// The size the embedded shell should be told it has, for a screen of this
/// size. Needed before the first frame is drawn, so the shell starts at the
/// right size rather than redrawing itself once.
pub fn shell_area_size(area: Rect) -> (u16, u16) {
    let cols = area.width.saturating_sub(MARGIN * 2);
    (shell_rows_cap(area.height).max(1), cols.max(1))
}

pub fn draw(frame: &mut Frame, app: &App) {
    let area = frame.area();

    let shell_open = app.input_mode == InputMode::Shell && app.pty.is_some();

    // One box at the bottom either way, in the same place: agnt's prompt, or
    // the shell's. Switching modes changes what is in the text area, not
    // where it is or how the screen is divided.
    // The inside of the bottom box, which both of the branches below measure
    // against and which `draw_compose` then draws into.
    let inner_w = area.width.saturating_sub(MARGIN * 2).max(1);

    // How many rows of shell there are to show, and whether it has drawn
    // anything yet. Read once: `vt100` rebuilds the screen's text on every
    // call, and the draw path runs on every keystroke and every chunk of
    // shell output.
    let shell_rows = app.pty.as_ref().map(|p| p.drawn_rows());

    // The prompt, built once. Measuring it with `line_count` asks the same
    // wrapper that will draw it, so the box cannot come out a row short of
    // what it holds — a hand-rolled estimate counted characters where
    // ratatui breaks on words.
    let prompt = (!shell_open).then(|| compose_prompt(app, inner_w as usize));

    let compose_h = if shell_open {
        // As tall as the shell is using, capped. An idle prompt is one line,
        // and a command's output grows the box to fit — the same way the task
        // prompt grows with the text typed into it.
        let used = shell_rows.unwrap_or(0).max(1);
        1 + used.clamp(1, shell_rows_cap(area.height)) + 1
    } else {
        // The prompt grows with the task typed into it, up to a third of the
        // screen.
        let grow_cap = (area.height / 3).clamp(1, 6);
        let used = prompt
            .as_ref()
            .map_or(1, |p| p.line_count(inner_w) as u16)
            .clamp(1, grow_cap);
        1 + used + 1
    };

    // Detail line, then any problems, then the key hint. The detail line is
    // always there — blank when nothing is selected — so the cursor moving
    // never changes the height of anything.
    let status_h = 2
        + u16::from(app.metadata_error.is_some())
        + u16::from(app.has_provider_problem())
        + u16::from(app.footer_notice().is_some());

    let [header, body, compose, status] = Layout::vertical([
        Constraint::Length(4),
        Constraint::Min(3),
        Constraint::Length(compose_h),
        Constraint::Length(status_h),
    ])
    .areas(area);

    draw_header(frame, header, app);
    if body.width >= PANEL_MIN_WIDTH {
        let [list, panel] =
            Layout::horizontal([Constraint::Percentage(55), Constraint::Percentage(45)]).areas(body);
        draw_table(frame, list, app);
        draw_conversation(frame, panel, app);
    } else {
        draw_table(frame, body, app);
        // Not on screen, so nothing is under the wheel or being read.
        app.conversation_area.set(Rect::default());
        *app.conversation_scroll.borrow_mut() = None;
    }
    if shell_open {
        draw_shell(frame, compose, app, shell_rows.unwrap_or(0));
    } else if let Some(prompt) = prompt {
        draw_compose(frame, compose, prompt);
    }
    draw_status(frame, status, app);
    draw_dialog(frame, area, app);
}

/// The shell, in the text area's own box.
///
/// Nothing here interprets the content: `vt100` has already turned the
/// shell's output into a grid of cells, colours and all, and `tui-term` draws
/// that grid. The bottom row of that grid is the shell's prompt, which is
/// what makes this a text area — the user types into their own shell, with
/// their own prompt, where agnt's prompt would otherwise be. The real cursor
/// is placed on it so it blinks where they are typing.
fn draw_shell(frame: &mut Frame, outer: Rect, app: &App, drawn_rows: u16) {
    let block = Block::default()
        .borders(Borders::TOP | Borders::BOTTOM)
        .border_style(theme::rule());
    let area = with_margin(block.inner(outer));
    frame.render_widget(block, outer);

    let Some(pty) = app.pty.as_ref() else {
        return;
    };
    let Ok(parser) = pty.parser().lock() else {
        return;
    };
    let screen = parser.screen();

    // Until the shell has drawn anything there is nothing to show, and an
    // empty box looks broken rather than busy. How long this lasts is the
    // shell's own configuration — `direnv` sourcing a nix dev shell is
    // seconds — so it says which shell is being waited for.
    if drawn_rows == 0 {
        frame.render_widget(
            Paragraph::new(Line::styled(
                text::truncate_to_width(
                    &format!("starting {}…", short_path(pty.program())),
                    area.width as usize,
                ),
                Style::default().add_modifier(Modifier::DIM),
            )),
            area,
        );
        return;
    }

    frame.render_widget(tui_term::widget::PseudoTerminal::new(screen), area);

    if !screen.hide_cursor() {
        let (row, col) = screen.cursor_position();
        if row < area.height && col < area.width {
            frame.set_cursor_position((area.x + col, area.y + row));
        }
    }
}

/// Three lines and a gap, the shape the agent view uses: what this is, where
/// it is pointed, and what is in it.
fn draw_header(frame: &mut Frame, area: Rect, app: &App) {
    let area = with_margin(area);
    let width = area.width as usize;

    // The same glyph a row wears, in front of the count it belongs to, so
    // the header speaks the language the list speaks rather than spelling it
    // out separately.
    let mut summary: Vec<Span<'static>> = Vec::new();
    for (state, n) in app.state_summary() {
        if !summary.is_empty() {
            summary.push(Span::raw("   "));
        }
        // A folded group has no one state, so it gets the neutral mark and
        // the word that describes the folding rather than a state's own.
        let (glyph, label) = match state {
            Some(s) => (Span::styled(state_glyph(s), state_style(s)), s.short_label()),
            None => (Span::styled("·", theme::muted()), "in history"),
        };
        summary.push(glyph);
        summary.push(Span::styled(format!(" {n} {label}"), theme::muted()));
    }
    if summary.is_empty() {
        summary.push(Span::styled("no sessions", theme::muted()));
    }

    // The directory wears the same mark here as in the prompt and on every
    // row, so it reads as the same thing in all three places.
    let folder = match Skin::current() {
        Skin::Bubbles => format!("{} ", bubbles::FOLDER),
        Skin::Plain => String::new(),
    };
    let mut second = format!(
        "{} view · {folder}{}",
        app.view.label(),
        short_path(&app.shell_cwd)
    );
    if !app.query.is_empty() || app.mode == Mode::Search {
        second.push_str(&format!("  ·  search: {}_", app.query));
    }
    if app.refresh_announced() {
        second.push_str("  ·  refreshing");
    }

    frame.render_widget(
        Paragraph::new(vec![
            Line::styled("agnt", theme::accent().add_modifier(Modifier::BOLD)),
            Line::styled(
                text::truncate_to_width(&second, width),
                Style::default().add_modifier(Modifier::DIM),
            ),
            Line::from(summary),
        ]),
        area,
    );
}

/// How agnt draws the things it puts in pills: the prompt, and each row's
/// second line.
///
/// `Bubbles` follows oh-my-posh's `bubblesextra`: each piece of context is a
/// rounded pill, which is what the author of this tool has in their own
/// shell, so the two prompts look like the same machine. It needs a Nerd Font
/// for the caps and the folder mark; without one they come out as blank boxes
/// or, worse, as glyphs the terminal gives a different advance width, which
/// puts every column after them out by one.
///
/// That cannot be detected from inside a terminal, so it is a choice rather
/// than a guess: `AGNT_STYLE=plain` gets the same prompt without the glyphs
/// or the colours.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Skin {
    #[default]
    Bubbles,
    Plain,
}

impl Skin {
    /// Read once: it cannot change while the program runs, and the prompt is
    /// rebuilt on every frame.
    pub fn current() -> Self {
        static CHOICE: std::sync::OnceLock<Skin> = std::sync::OnceLock::new();
        *CHOICE.get_or_init(|| match std::env::var("AGNT_STYLE").as_deref() {
            Ok("plain") => Self::Plain,
            _ => Self::Bubbles,
        })
    }
}

/// `bubblesextra`, as far as a prompt with two things to say needs it.
///
/// The caps are drawn in the fill colour against the terminal's own
/// background, which is what makes a rectangle of background colour read as a
/// rounded pill. The palette is the theme's: one fill for every bubble, and a
/// colour per segment on top of it.
mod bubbles {
    use ratatui::style::Color;

    /// Rounded left and right caps, and the folder mark the theme's path
    /// segment uses. All three are Nerd Font glyphs.
    pub const LEFT: &str = "\u{e0b6}";
    pub const RIGHT: &str = "\u{e0b4}";
    pub const FOLDER: &str = "\u{e5ff}";

    /// The one fill every bubble shares, `#29315A`.
    pub const FILL: Color = Color::Rgb(0x29, 0x31, 0x5a);
    /// The theme's path green, `#3EC669`.
    pub const PATH: Color = Color::Rgb(0x3e, 0xc6, 0x69);
    /// The blue it gives a language segment, `#7FD5EA`, for the agent.
    pub const AGENT: Color = Color::Rgb(0x7f, 0xd5, 0xea);

    /// Two caps and a space either side of the content.
    pub const OVERHEAD: usize = 2;
}

/// One pill: a cap, the content on the fill, and a cap.
fn bubble(content: String, fg: ratatui::style::Color) -> Vec<Span<'static>> {
    vec![
        Span::styled(bubbles::LEFT, Style::default().fg(bubbles::FILL)),
        Span::styled(content, Style::default().fg(fg).bg(bubbles::FILL)),
        Span::styled(bubbles::RIGHT, Style::default().fg(bubbles::FILL)),
    ]
}

/// What the prompt says before the cursor: which agent will take the task,
/// and where it will run.
///
/// Both used to live on a second line under the prompt, which meant reading
/// down to answer "where is this going?" while typing across. They are the
/// subject of the sentence the user is writing, so they belong in front of
/// it, the way a shell puts the directory in front of the command.
fn prompt_prefix(app: &App, width: usize, style: Skin) -> Vec<Span<'static>> {
    let provider = app.draft.provider;

    // At most a third of the line, so there is always room to type. The
    // agent is short and fixed; the path is the part that has to give.
    let room = (width / 3).min(40);

    match style {
        Skin::Plain => vec![
            Span::styled(
                format!("{} {}", provider.icon(), provider.label()),
                theme::accent(),
            ),
            Span::styled(
                format!("  {}  ", short_path_within(&app.new_session_cwd(), room)),
                theme::muted(),
            ),
        ],
        Skin::Bubbles => {
            let path = short_path_within(&app.new_session_cwd(), room.saturating_sub(bubbles::OVERHEAD + 2));
            let mut spans = bubble(
                format!(" {} {} ", provider.icon(), provider.label()),
                bubbles::AGENT,
            );
            spans.push(Span::raw(" "));
            spans.extend(bubble(format!(" {} {} ", bubbles::FOLDER, path), bubbles::PATH));
            // One space, and then whatever is being typed. The pill's own
            // rounded edge is the hard edge the eye needs to find where the
            // typing starts, so there is nothing left for a caret to do.
            spans.push(Span::raw(" "));
            spans
        }
    }
}

fn spans_width(spans: &[Span]) -> usize {
    spans.iter().map(|s| s.content.as_ref().width()).sum()
}

/// The new-session prompt. It is always live — typing anywhere in the list
/// lands here — so it is drawn as an active field rather than as a hint.
fn compose_prompt(app: &App, width: usize) -> Paragraph<'static> {
    let mut spans = prompt_prefix(app, width, Skin::current());
    if app.draft.buffer.is_empty() {
        spans.push(Span::styled("Describe a task for a new session", theme::muted()));
    } else {
        // At the end the caret is the `_` after the text; inside it, the
        // character under the caret is drawn reversed, the way a block
        // cursor sits on a letter without moving the rest of the line. On a
        // line break there is no letter, so a reversed space stands in.
        let buffer = &app.draft.buffer;
        let (before, after) = buffer.split_at(app.draft.cursor());
        let mut rest = after.chars();
        let caret = match rest.next() {
            None => Span::styled("_", theme::accent()),
            Some('\n') => Span::styled(" \n", Style::default().add_modifier(Modifier::REVERSED)),
            Some(c) => Span::styled(c.to_string(), Style::default().add_modifier(Modifier::REVERSED)),
        };
        spans.push(Span::raw(before.to_string()));
        spans.push(caret);
        spans.push(Span::raw(rest.as_str().to_string()));
    }
    // Wrapping puts continuation lines at the left margin rather than under
    // the prefix: a task long enough to wrap is easier to read on full-width
    // lines than in a column the width of what is left after it. Line breaks
    // from Shift+Enter start their lines there too.
    Paragraph::new(split_lines(spans)).wrap(Wrap { trim: false })
}

/// Break a run of spans into lines at each `\n`, keeping every piece's style.
fn split_lines(spans: Vec<Span<'static>>) -> Vec<Line<'static>> {
    let mut lines = vec![Line::default()];
    for span in spans {
        let mut parts = span.content.split('\n');
        if let Some(first) = parts.next()
            && !first.is_empty()
        {
            lines
                .last_mut()
                .unwrap()
                .push_span(Span::styled(first.to_string(), span.style));
        }
        for part in parts {
            let mut line = Line::default();
            if !part.is_empty() {
                line.push_span(Span::styled(part.to_string(), span.style));
            }
            lines.push(line);
        }
    }
    lines
}

fn draw_compose(frame: &mut Frame, outer: Rect, prompt: Paragraph<'static>) {
    let block = Block::default()
        .borders(Borders::TOP | Borders::BOTTOM)
        .border_style(theme::rule());
    let area = with_margin(block.inner(outer));
    frame.render_widget(block, outer);
    // A task taller than the box keeps its end, where the typing is, in view.
    let lines = u16::try_from(prompt.line_count(area.width)).unwrap_or(u16::MAX);
    let prompt = prompt.scroll((lines.saturating_sub(area.height), 0));
    frame.render_widget(prompt, area);
}

/// A directory short enough to sit beside the prompt: `$HOME` becomes `~`,
/// and a still-long path keeps its last components, which are the ones that
/// identify the checkout. Worktree paths are long enough that the head is the
/// part worth dropping.
pub fn short_path(path: &std::path::Path) -> String {
    short_path_within(path, 40)
}

/// The same, but told how much room it has.
///
/// The prompt puts the directory in front of what is being typed, so on a
/// narrow terminal a long path would leave a few columns for the task. The
/// last components are the ones that identify the checkout, so the head is
/// what gets dropped.
pub fn short_path_within(path: &std::path::Path, max: usize) -> String {
    let max = max.max(8);
    let text = path.to_string_lossy();
    let tilde = match std::env::var_os("HOME") {
        Some(home) => {
            let home = home.to_string_lossy().into_owned();
            match text.strip_prefix(&home) {
                Some(rest) => format!("~{rest}"),
                None => text.clone().into_owned(),
            }
        }
        None => text.clone().into_owned(),
    };
    if tilde.width() <= max {
        return tilde;
    }
    let parts: Vec<&str> = tilde.split('/').filter(|p| !p.is_empty()).collect();
    let mut kept: Vec<&str> = Vec::new();
    let mut used = 1; // the leading ellipsis
    for part in parts.iter().rev() {
        let next = used + part.width() + 1;
        if next > max && !kept.is_empty() {
            break;
        }
        used = next;
        kept.push(part);
    }
    kept.reverse();
    format!("\u{2026}/{}", kept.join("/"))
}

/// Links as text, empty when there are none. A placeholder dash in a column
/// that is usually empty reads as a typo rather than as "nothing here".
fn links_text(v: &SessionView) -> String {
    v.links()
        .iter()
        .map(|l| l.short_label())
        .collect::<Vec<_>>()
        .join(" · ")
}

/// Column widths in terminal cells.
const W_AGENT: usize = 8;
const W_ICON: usize = 2;
const W_BRANCH: usize = 22;
const W_LINKS: usize = 20;
const W_MARKER: usize = 2;
const W_GLYPH: usize = 2;
/// The most of a permission request a card's second line gives.
const W_ASKS: usize = 40;

/// A state's glyph. Paired with a word or a tally everywhere it appears —
/// state is never conveyed by colour alone, and a glyph alone is
/// the same mistake in a different alphabet.
fn state_glyph(state: RuntimeState) -> &'static str {
    match state {
        RuntimeState::WaitingApproval | RuntimeState::WaitingInput => "●",
        // `◐` is rare enough that terminals fall back to another font for it,
        // which changes its advance width and shifts the whole row. `*` is in
        // every font at exactly one cell, and reads as "busy".
        RuntimeState::Running | RuntimeState::Starting => "*",
        RuntimeState::Idle => "○",
        RuntimeState::Stopped => "·",
        RuntimeState::Error => "!",
        RuntimeState::Unknown => "?",
    }
}

fn state_style(state: RuntimeState) -> Style {
    theme::state(state)
}

/// What the footer says about the selected session: where it is, how it is
/// filed, and its short id. In the repository view it also gives the
/// uncommitted work, which the compact rows there have no room for. One
/// line, always present, so moving the cursor changes what it says and never
/// where anything sits.
fn detail_text(v: &SessionView, with_changes: bool, asks: Option<&str>) -> String {
    let mut facts = match asks {
        Some(what) => format!("asks: {what}  ·  {}", short_path(&v.session.cwd)),
        None => short_path(&v.session.cwd),
    };
    let changes = v.changes_label();
    if with_changes && !changes.is_empty() {
        facts.push_str(&format!("  ·  {changes}"));
    }
    if v.workflow() != WorkflowState::Unclassified {
        facts.push_str(&format!("  ·  {}", v.workflow().label().to_lowercase()));
    }
    facts.push_str(&format!("  ·  {}", v.key().short_id()));
    if v.is_hidden() {
        facts.push_str("  ·  hidden");
    }
    if let Some(preview) = v.session.preview.as_deref().filter(|p| !p.trim().is_empty()) {
        facts.push_str(&format!("  ·  {}", text::sanitize(preview)));
    }
    facts
}

/// A session as two lines: the task, then everything that qualifies it.
/// Used by the status and workflow views.
fn card_lines(
    v: &SessionView,
    width: usize,
    now: DateTime<Utc>,
    selected: bool,
    suffix: &str,
    asks: Option<&str>,
) -> Vec<Line<'static>> {
    let links = links_text(v);
    let links_w = if links.is_empty() { 0 } else { links.width() + 2 };
    let title_w = width.saturating_sub(W_GLYPH + W_ICON + links_w).max(4);

    // A session with no name falls back to its id. An id is not a title, so it
    // is not styled like one — bolding it draws the eye to the least
    // informative rows in the list.
    let (title, source) = v.title();
    let title_style = match (source, selected) {
        (TitleSource::ShortId, _) => theme::muted(),
        (_, true) => theme::accent().add_modifier(Modifier::BOLD),
        (_, false) => Style::default().add_modifier(Modifier::BOLD),
    };

    let mut first = vec![
        Span::styled(
            text::pad_to_width(state_glyph(v.state()), W_GLYPH),
            state_style(v.state()),
        ),
        // The provider's mark, dim so it identifies without competing with
        // the state glyph beside it or the title after it.
        Span::styled(
            text::pad_to_width(v.session.provider().icon(), W_ICON),
            theme::muted(),
        ),
        Span::styled(
            text::pad_to_width(&format!("{}{suffix}", text::sanitize(&title)), title_w),
            title_style,
        ),
    ];
    if links_w > 0 {
        first.push(Span::raw("  "));
        first.push(Span::styled(links, theme::link()));
    }

    // Always two lines. The selected row changes colour, never height: a row
    // that grew under the cursor pushed every row below it as the cursor
    // moved, and the list looked as though it was shuffling.
    vec![Line::from(first), meta_line(v, width, now, selected, asks)]
}

/// A card's second line: agent, state in words, where, and how long ago,
/// separated by middots.
///
/// It was badges for a while — the same shape the prompt uses — and reverted:
/// a badge per field, times every row on screen, turns a list into a field of
/// outlined boxes. The prompt can afford the shape because it is one line and
/// the place the user acts. A list is for scanning, and plain text with a
/// separator scans better than anything with edges on it.
/// `asks` is what the session's permission request would do, shown beside
/// the state so the row says what needs approving without opening it.
fn meta_line(
    v: &SessionView,
    width: usize,
    now: DateTime<Utc>,
    selected: bool,
    asks: Option<&str>,
) -> Line<'static> {
    let mut place = v.repo();
    if let Some(b) = v.branch_or_worktree() {
        place.push_str(&format!(" / {b}"));
    }

    let state = match asks {
        Some(what) => format!("{}: {}", v.state_label(), text::truncate_to_width(what, W_ASKS)),
        None => v.state_label(),
    };
    let mut meta = vec![v.session.provider().label().to_string(), state];
    meta.push(place);
    // Uncommitted work in the directory: what the agent has changed and not
    // yet committed. A clean tree says nothing. Before the age, which a
    // narrow card can lose with less harm.
    let changes = v.changes_label();
    if !changes.is_empty() {
        meta.push(changes);
    }
    meta.extend(v.age(now));
    let second = format!("{}{}", " ".repeat(W_GLYPH), meta.join(" · "));

    // The selected card's second line keeps full contrast so it reads as
    // part of the row the cursor is on.
    let style = if selected {
        Style::default()
    } else {
        theme::muted()
    };
    Line::styled(text::truncate_to_width(&second, width), style)
}

/// A session as one line under a repository heading. The repository is already
/// on the group row, so the branch is what tells two rows apart.
fn compact_line(v: &SessionView, width: usize, now: DateTime<Utc>, suffix: &str) -> Line<'static> {
    let age = v.age(now).unwrap_or_default();
    let fixed = W_GLYPH + W_AGENT + 1 + W_BRANCH + 1 + W_LINKS + 1 + 4;
    let title_w = width.saturating_sub(fixed).max(4);
    let (title, source) = v.title();
    let title_style = match source {
        TitleSource::ShortId => Style::default().add_modifier(Modifier::DIM),
        _ => Style::default(),
    };

    Line::from(vec![
        Span::styled(
            text::pad_to_width(state_glyph(v.state()), W_GLYPH),
            state_style(v.state()),
        ),
        Span::raw(text::pad_to_width(
            &format!("{} {}", v.session.provider().icon(), v.session.provider().label()),
            W_AGENT,
        )),
        Span::raw(" "),
        Span::styled(
            text::pad_to_width(&format!("{}{suffix}", text::sanitize(&title)), title_w),
            title_style,
        ),
        Span::raw(" "),
        Span::styled(
            text::pad_to_width(&v.branch_or_worktree().unwrap_or_default(), W_BRANCH),
            Style::default().add_modifier(Modifier::DIM),
        ),
        Span::raw(" "),
        Span::styled(text::pad_to_width(&links_text(v), W_LINKS), theme::link()),
        Span::styled(text::pad_to_width(&age, 4), theme::muted()),
    ])
}

/// A group heading. In the repository view it carries the tally, which is what
/// lets a repo say what is inside it without being expanded.
/// A heading wears the colour of what it holds. In the status view every
/// member shares a state, so the heading takes that state's colour; a mixed
/// group — a repository — stays neutral and lets its tally carry the colour.
fn group_style(h: &GroupHeader) -> Style {
    let all = |n: usize| n > 0 && n == h.count;
    let base = if all(h.needs_you) {
        theme::state(RuntimeState::WaitingInput)
    } else if all(h.running) {
        theme::state(RuntimeState::Running)
    } else if all(h.resting) {
        theme::muted()
    } else {
        Style::default()
    };
    base.add_modifier(Modifier::BOLD)
}

fn group_line(h: &GroupHeader, view: View, width: usize) -> Line<'static> {
    // A folded group announces itself, so nothing is silently missing.
    let label = if h.collapsed {
        format!("▸ {}", h.label)
    } else {
        h.label.clone()
    };
    // A bare number. It was a badge for a while: one edge drawn around one
    // count is cheaper than the row badges were, but it is the same idea, and
    // the prompt is the one place on the screen that wears that shape.
    let mut left = vec![
        Span::styled(label, group_style(h)),
        Span::styled(format!(" {}", h.count), theme::muted()),
    ];

    // The tally's glyphs each wear their state's colour, so a repository row
    // says at a glance whether anything in it needs you.
    if view != View::Repository {
        let used = spans_width(&left);
        left.push(rule_to(width, used));
        return Line::from(left);
    }

    let tally: Vec<Span<'static>> = vec![
        Span::styled("●", theme::state(RuntimeState::WaitingInput)),
        Span::styled(format!(" {}  ", h.needs_you), theme::muted()),
        Span::styled("*", theme::state(RuntimeState::Running)),
        Span::styled(format!(" {}  ", h.running), theme::muted()),
        Span::styled("○", Style::default()),
        Span::styled(format!(" {}  ", h.idle), theme::muted()),
        Span::styled("·", theme::muted()),
        Span::styled(format!(" {}", h.resting), theme::muted()),
    ];
    let left_w = spans_width(&left);
    let tally_w = spans_width(&tally);

    let mut spans = left;
    spans.push(rule_to(width, left_w + tally_w));
    spans.extend(tally);
    Line::from(spans)
}

/// The hairline that carries a heading across to whatever sits on the right.
///
/// A heading with nothing after it floats above its rows without saying how
/// far its group reaches. A dim rule ties the two ends of the line together
/// and costs no row of its own; it is the quietest thing on the screen, so it
/// organises without competing.
fn rule_to(width: usize, used: usize) -> Span<'static> {
    // A space either side, so the rule never touches the text.
    let span = width.saturating_sub(used).saturating_sub(2);
    if span == 0 {
        return Span::raw(" ".repeat(width.saturating_sub(used)));
    }
    Span::styled(format!(" {} ", "\u{2500}".repeat(span)), theme::rule())
}

fn draw_table(frame: &mut Frame, area: Rect, app: &App) {
    let rows = app.rows();
    app.list_hits.borrow_mut().clear();
    if rows.is_empty() {
        let msg = if app.session_count() == 0 {
            "No sessions. Press r to refresh, n to start one. Provider status is on the line below."
        } else {
            "No rows match. Press / to change the search, H to show hidden rows."
        };
        frame.render_widget(Paragraph::new(msg).wrap(Wrap { trim: true }), area);
        return;
    }

    let total = (area.width as usize).saturating_sub(W_MARKER);
    let now = Utc::now();
    let mut selected_index = None;

    // Two conversations can honestly share a name — a fork, or a rename that
    // kept both rollouts. Showing the id only on the ones that collide keeps
    // them apart without putting an id on every row.
    let mut seen: BTreeMap<String, usize> = BTreeMap::new();
    for row in &rows {
        if let ListRow::Session(v) = row {
            *seen.entry(v.title().0).or_default() += 1;
        }
    }

    // The cursor is a bar in the margin, not a reversed row. Every line of the
    // selected item carries it, so a three-line card reads as one thing.
    let gutter = |lines: Vec<Line<'static>>, selected: bool| -> Vec<Line<'static>> {
        lines
            .into_iter()
            .map(|mut line| {
                let mark = if selected {
                    Span::styled("▌ ", theme::accent())
                } else {
                    Span::raw("  ")
                };
                line.spans.insert(0, mark);
                line
            })
            .collect()
    };

    let items: Vec<ListItem> = rows
        .iter()
        .enumerate()
        .map(|(i, row)| match row {
            // A blank line above each heading but the first, so groups read
            // as separate sections, and one below it, so the heading stands
            // off from its rows. A folded heading has no rows and takes none.
            ListRow::Group(h) => {
                let line = group_line(h, app.view, total);
                let mut lines = Vec::with_capacity(3);
                if i != 0 {
                    lines.push(Line::raw(""));
                }
                lines.push(line);
                if !h.collapsed {
                    lines.push(Line::raw(""));
                }
                ListItem::new(gutter(lines, false))
            }
            ListRow::Session(v) => {
                let selected = app.selected.as_ref() == Some(v.key());
                if selected {
                    selected_index = Some(i);
                }
                let (title, source) = v.title();
                let suffix = if source != TitleSource::ShortId && seen.get(&title).copied().unwrap_or(0) > 1 {
                    format!("  {}", v.key().short_id())
                } else {
                    String::new()
                };
                let mut style = Style::default();
                if v.is_hidden() {
                    style = style.add_modifier(Modifier::DIM);
                }
                let asks = app.approval_for(v.key()).map(|p| p.description.headline.clone());
                let lines = if app.view.is_cards() {
                    card_lines(v, total, now, selected, &suffix, asks.as_deref())
                } else {
                    vec![compact_line(v, total, now, &suffix)]
                };
                ListItem::new(gutter(lines, selected)).style(style)
            }
        })
        .collect();

    // Where each item lands. The scroll is worked out here rather than left
    // to the widget, so the rows a click can land on are known: the list
    // starts at the top and scrolls only as far as it takes to show the
    // selected item at the bottom, which is what the widget would do itself.
    let heights: Vec<u16> = items.iter().map(|i| i.height() as u16).collect();
    let mut offset = 0;
    if let Some(sel) = selected_index {
        let mut used: u16 = heights[..=sel].iter().sum();
        while used > area.height && offset < sel {
            used -= heights[offset];
            offset += 1;
        }
    }
    let mut hits = app.list_hits.borrow_mut();
    let mut y = area.y;
    for (row, &h) in rows.iter().zip(&heights).skip(offset) {
        if y >= area.bottom() {
            break;
        }
        if let ListRow::Session(v) = row {
            let h = h.min(area.bottom() - y);
            hits.push(RowHit {
                area: Rect::new(area.x, y, area.width, h),
                key: v.key().clone(),
            });
        }
        y = y.saturating_add(h);
    }

    // Selection is drawn by the gutter above; the widget only scrolls to it.
    let list = List::new(items).highlight_symbol("");
    let mut state = ListState::default().with_offset(offset);
    state.select(selected_index);
    frame.render_stateful_widget(list, area, &mut state);
}

/// The narrowest terminal that gets the conversation panel. Below this the
/// list keeps the whole width, since a card squeezed under ~70 columns loses
/// its detail line before the panel would show anything useful.
const PANEL_MIN_WIDTH: u16 = 130;

/// The selected session's recent turns, newest at the bottom unless the user
/// scrolled back.
fn draw_conversation(frame: &mut Frame, area: Rect, app: &App) {
    app.conversation_area.set(area);
    let block = Block::default()
        .borders(Borders::LEFT)
        .border_style(theme::rule())
        .title(Span::styled(" conversation ", theme::muted()));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let mut inner = Rect {
        x: inner.x + 1,
        width: inner.width.saturating_sub(1),
        ..inner
    };

    // What the session needs from the user stays on the bottom line, under
    // the turns, however far they are scrolled.
    let selected = app.selected.as_ref();
    if let Some(pin) = selected.and_then(|k| needs_you(app, k)) {
        inner.height = inner.height.saturating_sub(1);
        let pin = text::truncate_to_width(&pin, usize::from(inner.width));
        let at = Rect {
            y: inner.bottom(),
            height: 1,
            ..inner
        };
        frame.render_widget(Line::styled(pin, theme::state(RuntimeState::WaitingApproval)), at);
    }

    let turns = selected
        .and_then(|k| app.conversations.get(k))
        .filter(|t| !t.is_empty());
    let Some(turns) = turns else {
        let note = Paragraph::new(Span::styled("No conversation to show.", theme::muted()));
        frame.render_widget(note, inner);
        *app.conversation_scroll.borrow_mut() = None;
        return;
    };
    let agent = selected.map_or("agent", |k| k.provider.label());
    let lines = conversation_lines(turns, agent, usize::from(inner.width), chrono::Local::now());

    // Pin the newest turn to the bottom, less what the user scrolled back.
    let para = Paragraph::new(lines).wrap(Wrap { trim: false });
    let total = u16::try_from(para.line_count(inner.width)).unwrap_or(u16::MAX);
    let bottom = total.saturating_sub(inner.height);
    let mut scroll = app.conversation_scroll.borrow_mut();
    *scroll = scroll.take().filter(|s| Some(&s.key) == selected && bottom > 0);
    let back = scroll.as_mut().map_or(0, |s| {
        s.back = s.back.min(bottom);
        s.back
    });
    frame.render_widget(para.scroll((bottom - back, 0)), inner);
    if back > 0 {
        let more = Line::styled(" ↓ newer below ", theme::muted()).right_aligned();
        frame.render_widget(more, Rect { height: 1, ..area });
    }
}

/// The last tool calls of a run that are shown one per line. Earlier ones
/// are counted on one line, so a long run does not bury the messages.
const TOOL_RUN_SHOWN: usize = 3;

/// The session's turns as panel lines: each message under who wrote it and
/// when, and its tool calls one dim line each.
fn conversation_lines(
    turns: &[Turn],
    agent: &str,
    width: usize,
    now: chrono::DateTime<chrono::Local>,
) -> Vec<Line<'static>> {
    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut rest = turns;
    while let Some(turn) = rest.first() {
        if turn.role == Role::Tool {
            let run = rest.iter().take_while(|t| t.role == Role::Tool).count();
            let (hidden, shown) = rest[..run].split_at(run.saturating_sub(TOOL_RUN_SHOWN));
            if !hidden.is_empty() {
                let failed = hidden.iter().filter(|t| t.failed).count();
                let calls = if hidden.len() == 1 { "call" } else { "calls" };
                let mut note = format!("  … {} earlier tool {calls}", hidden.len());
                if failed > 0 {
                    note.push_str(&format!(", {failed} failed"));
                }
                lines.push(Line::styled(note, theme::muted()));
            }
            for t in shown {
                let (mark, style) = if t.failed {
                    ("✗ ", theme::state(RuntimeState::Error))
                } else {
                    ("› ", theme::muted())
                };
                let line = text::truncate_to_width(&format!("  {mark}{}", t.text), width);
                lines.push(Line::styled(line, style));
            }
            rest = &rest[run..];
            continue;
        }
        let (who, style) = match turn.role {
            Role::User => ("you", theme::accent().add_modifier(Modifier::BOLD)),
            _ => (agent, Style::default().add_modifier(Modifier::BOLD)),
        };
        let mut head = vec![Span::styled(who.to_string(), style)];
        if let Some(at) = turn.at {
            head.push(Span::styled(format!("  {}", turn_time(at, now)), theme::muted()));
        }
        lines.push(Line::raw(""));
        lines.push(Line::from(head));
        lines.extend(markdown::render(&turn.text, width));
        rest = &rest[1..];
    }
    lines
}

/// A turn's local time: the clock alone today, with the date before that.
fn turn_time(at: DateTime<Utc>, now: chrono::DateTime<chrono::Local>) -> String {
    let at = at.with_timezone(&chrono::Local);
    if at.date_naive() == now.date_naive() {
        at.format("%H:%M").to_string()
    } else {
        at.format("%b %-d %H:%M").to_string()
    }
}

/// What the session is waiting on the user for, if anything: the
/// permission request agnt holds for it, or the state its tool reports.
fn needs_you(app: &App, key: &crate::model::SessionKey) -> Option<String> {
    if let Some(p) = app.approval_for(key) {
        return Some(format!(
            "Needs approval: {} · Enter to answer",
            p.description.headline
        ));
    }
    match app.selected_view().filter(|v| v.key() == key)?.state() {
        RuntimeState::WaitingApproval => Some("Needs approval · Enter to attach and answer".into()),
        RuntimeState::WaitingInput => Some("Waiting for your answer · Enter to attach".into()),
        _ => None,
    }
}

/// One line of keys for what you are doing now, and nothing else unless
/// something is wrong. A working provider does not need to announce itself,
/// and the full key list is behind `?` rather than across the screen.
fn draw_status(frame: &mut Frame, area: Rect, app: &App) {
    let area = with_margin(area);
    let width = area.width as usize;
    let mut lines = Vec::new();

    // The selected session's details live here, on a line that is always
    // present, rather than on the row itself.
    let detail = app
        .selected_view()
        .map(|v| {
            // The compact rows have no room for the request, so the footer
            // says it there.
            let asks = (!app.view.is_cards())
                .then(|| app.approval_for(v.key()).map(|p| p.description.headline.clone()))
                .flatten();
            detail_text(&v, !app.view.is_cards(), asks.as_deref())
        })
        .unwrap_or_default();
    lines.push(Line::from(text::truncate_to_width(&detail, width)));

    if let Some(notice) = app.footer_notice() {
        lines.push(Line::from(text::truncate_to_width(notice, width)));
    }

    if let Some(err) = &app.metadata_error {
        lines.push(Line::from(text::truncate_to_width(
            &format!("metadata editing disabled: {}", text::sanitize(err)),
            width,
        )));
    }
    for (provider, status) in app.provider_status.iter().filter(|(_, s)| !s.ok) {
        lines.push(Line::from(text::truncate_to_width(
            &format!("{}: {}", provider.label(), text::sanitize(&status.note)),
            width,
        )));
    }

    let hint = match app.input_mode {
        // Every other key belongs to the shell, so the only one worth naming
        // is the one that comes back.
        InputMode::Shell => "shift-tab back to the list · the shell has every other key",
        InputMode::Task if !app.draft.buffer.trim().is_empty() => {
            "enter to start · ctrl+s to reply to the selected session · shift-enter for a new line · tab for agent · esc to clear"
        }
        InputMode::Task
            if app
                .selected
                .as_ref()
                .is_some_and(|k| app.approval_for(k).is_some()) =>
        {
            "enter to answer its permission request · type to start a session · ? for shortcuts"
        }
        InputMode::Task => {
            "type to start a session · enter to attach · shift-tab for a shell · ? for shortcuts"
        }
    };
    lines.push(Line::from(text::truncate_to_width(hint, width)));

    frame.render_widget(
        Paragraph::new(lines).style(Style::default().add_modifier(Modifier::DIM)),
        area,
    );
}

fn centered(area: Rect, width_pct: u16, height: u16) -> Rect {
    let [_, mid, _] = Layout::vertical([
        Constraint::Fill(1),
        Constraint::Length(height),
        Constraint::Fill(1),
    ])
    .areas(area);
    let [_, rect, _] = Layout::horizontal([
        Constraint::Fill(1),
        Constraint::Percentage(width_pct),
        Constraint::Fill(1),
    ])
    .areas(mid);
    rect
}

/// Cut `line` into rows of at most `width` columns, at any character, so
/// the count of rows is exact and nothing is wrapped out of sight.
fn hard_wrap(line: &str, width: usize) -> Vec<String> {
    use unicode_width::UnicodeWidthChar;
    let width = width.max(2);
    let mut out = vec![String::new()];
    let mut used = 0;
    for ch in line.chars() {
        let w = ch.width().unwrap_or(0);
        if used + w > width {
            out.push(String::new());
            used = 0;
        }
        out.last_mut().expect("never empty").push(ch);
        used += w;
    }
    out
}

/// What a session asks permission for, and the keys that answer it. Every
/// line is cut into rows here, so the rows counted are the rows drawn: the
/// keys are always on screen, and the request is shown whole when it fits.
/// When it does not, the dialog says so and offers no way to allow it, since
/// the user cannot have read what they would allow. Returns the lines and
/// whether the request is shown whole.
fn approval_dialog(app: &App, id: u64, width: usize, height: u16) -> (Vec<String>, bool) {
    let Some(p) = app.approval_by_id(id) else {
        return (vec!["Esc: back".into()], false);
    };
    let key = &p.key;
    let others = app.approvals_for(key).count();
    let mut head = match app.view_of(key) {
        Some(v) => vec![
            text::truncate_to_width(&v.title().0, width),
            format!("{} · {}", key.provider.label(), v.repo()),
        ],
        None => vec![crate::approval::reveal(&key.qualified())],
    };
    if others > 1 {
        let last = head.last_mut().expect("never empty");
        last.push_str(&format!(" · first of {others} requests"));
    }
    let d = &p.description;
    head.push(String::new());
    head.push(format!("It asks to use {}:", d.tool));

    let elsewhere = if app.can_attach(key.provider) {
        "Enter: answer in the session"
    } else {
        "Enter: answer where it runs"
    };
    let keys = format!("y: allow   n: deny   {elsewhere}   Esc: back");
    let cut_keys = format!("n: deny   {elsewhere}   Esc: back");
    let cut_note = "  It does not fit here, so it cannot be allowed from agnt.";
    let wrap = |lines: &[&str]| -> Vec<String> { lines.iter().flat_map(|l| hard_wrap(l, width)).collect() };
    let head = wrap(&head.iter().map(String::as_str).collect::<Vec<_>>());
    // The borders, the head, and what follows the request.
    let head_rows = head.len();
    let room = |tail: &[String]| usize::from(height).saturating_sub(2 + head_rows + tail.len());

    // Rows of the request, wrapped only as far as the screen could show.
    let whole_tail = wrap(&["", &keys]);
    let limit = room(&whole_tail) + 1;
    let mut body = Vec::new();
    let mut lines_in = 0;
    for line in &d.body {
        if body.len() >= limit {
            break;
        }
        body.extend(hard_wrap(&format!("  {line}"), width));
        lines_in += 1;
    }
    let mut lines = head;
    if d.cut == 0 && lines_in == d.body.len() && body.len() <= room(&whole_tail) {
        lines.extend(body);
        lines.extend(whole_tail);
        return (lines, true);
    }
    let more = format!("  … more lines than fit ({} in all)", d.body.len() + d.cut);
    let tail = wrap(&[&more, cut_note, "", &cut_keys]);
    body.truncate(room(&tail).max(1));
    lines.extend(body);
    lines.extend(tail);
    (lines, false)
}

/// Whether the permission request `id` is shown whole on a screen of this
/// size: worked out as drawing does, so only what was on screen can be
/// allowed.
pub fn approval_fits(app: &App, id: u64, screen: Rect) -> bool {
    let width = centered(screen, 80, screen.height).width;
    approval_dialog(app, id, usize::from(width.saturating_sub(2)), screen.height).1
}

fn draw_dialog(frame: &mut Frame, area: Rect, app: &App) {
    let width = centered(area, 80, area.height).width;
    let (title, body): (&str, Vec<String>) = match &app.mode {
        // The list, the search line and the prompt are drawn inline.
        Mode::Normal | Mode::Search => return,
        Mode::Shortcuts => (
            "Shortcuts",
            vec![
                "type            write a task for a new session".into(),
                "enter           start it, or attach to the selected row when the prompt is empty".into(),
                "shift+enter     new line in the task (also alt+enter, ctrl+j)".into(),
                "up / down       move".into(),
                "left / right    move the caret in the prompt; home / end (ctrl+a / ctrl+e) jump".into(),
                "ctrl+s          send the prompt's text to the selected session instead".into(),
                "tab             the new session's agent".into(),
                "shift-tab       put your shell in the text area, and come back from it".into(),
                "                it is a real terminal: completion, abbreviations and history".into(),
                "                are your shell's. Where it ends up is where a session starts.".into(),
                "".into(),
                "ctrl+t          cycle view: status, repository, workflow".into(),
                "ctrl+f          search".into(),
                "ctrl+o          show everything folded away: stopped, history, hidden".into(),
                "ctrl+r          refresh".into(),
                "delete          delete the selected session, when the prompt is empty (asks first)".into(),
                "enter on a row  that asks for permission: y allows, n denies, enter answers in the session".into(),
                "                (run `agnt hook install` once to have sessions ask here)".into(),
                "".into(),
                "in a dialog     enter confirms, esc backs out".into(),
                "ctrl+u / ctrl+w clear the prompt / delete a word".into(),
                "ctrl+c          clear the prompt, or quit when it is empty".into(),
                "".into(),
                "◆ Claude   ▲ Codex      ● needs you   * working   ○ idle   · stopped   ? unconfirmed".into(),
                "".into(),
                "any key closes this".into(),
            ],
        ),
        Mode::DeleteDialog { key, live } => {
            // Name the session the way the list does, so the user can tell
            // which one is about to go; the key alone is an opaque ID.
            let mut lines = match app.view_of(key) {
                // One line, so a long title cannot push the keys off.
                Some(v) => vec![
                    text::truncate_to_width(&v.title().0, usize::from(width.saturating_sub(2))),
                    format!(
                        "{} · {} · {}",
                        key.provider.label(),
                        v.state_label(),
                        v.repo()
                    ),
                ],
                None => vec![format!("target: {}", key.qualified())],
            };
            lines.push(
                "Permanently deletes the session through the tool's own CLI. This cannot be undone.".into(),
            );
            if *live {
                // Claude's delete stops the session first. Codex's stop only
                // interrupts a turn, and its delete does not wait on that.
                lines.push(match key.provider {
                    crate::model::Provider::Codex => {
                        "It is running in the Codex daemon: it is deleted without being interrupted first."
                    }
                    _ => "It is running: it is stopped first, then deleted.",
                }
                .into());
            }
            lines.push("Enter: delete   Esc: back   (typing goes back to the prompt)".into());
            ("Delete", lines)
        }
        Mode::ChooseAction { key } => (
            "Choose an operation",
            vec![
                format!("target: {}", key.qualified()),
                "The execution state is undecidable.  Enter: attach to a running conversation   r: resume a saved one   Esc: back"
                    .into(),
            ],
        ),
        Mode::Approval { id } => (
            "Permission request",
            approval_dialog(app, *id, usize::from(width.saturating_sub(2)), area.height).0,
        ),
        Mode::ReplyConfirm { key, text: reply, question } => {
            let inner = usize::from(width.saturating_sub(2));
            let mut lines = match app.view_of(key) {
                Some(v) => vec![
                    text::truncate_to_width(&v.title().0, inner),
                    format!("{} · {} · {}", key.provider.label(), v.state_label(), v.repo()),
                ],
                None => vec![format!("target: {}", key.qualified())],
            };
            lines.push(question.clone());
            lines.push(text::truncate_to_width(
                &format!("Reply: {}", reply.lines().next().unwrap_or_default()),
                inner,
            ));
            lines.push("Enter: stop it and send   Esc: back (the reply stays in the prompt)".into());
            ("Reply", lines)
        }
        Mode::QuitConfirm => (
            "Leave the list",
            vec![app.quit_note(), "Enter: quit   Esc: back".into()],
        ),
        Mode::Message(msg) => ("Message", vec![msg.clone(), "Press any key to close".into()]),
    };

    // Long lines wrap, so the height is counted after wrapping; counting
    // logical lines cut the last one, which is the one naming the keys.
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(theme::accent())
        .title(Span::styled(
            format!(" {title} "),
            theme::accent().add_modifier(Modifier::BOLD),
        ));
    let lines: Vec<Line> = body.into_iter().map(Line::from).collect();
    let paragraph = Paragraph::new(lines).block(block).wrap(Wrap { trim: false });
    // `line_count` adds the borders' rows but wraps at the width it is
    // given, so it gets the width inside the side borders.
    let height = u16::try_from(paragraph.line_count(width.saturating_sub(2))).unwrap_or(u16::MAX);
    let rect = centered(area, 80, height.max(3).min(area.height));
    frame.render_widget(Clear, rect);
    frame.render_widget(paragraph, rect);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::App;
    use crate::model::{Link, LinkSource, Provider, Runtime, RuntimeState, Session, SessionKey};
    use crate::providers::Discovery;
    use crate::storage::Paths;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    fn session(id: &str, title: &str, state: RuntimeState) -> Session {
        let mut s = Session::new(SessionKey::new(Provider::Claude, id), "/Users/me/src/api");
        s.title = Some(title.to_string());
        s.runtime = Runtime::observed(state, "test", chrono::Utc::now());
        // Discovered, not history: the list folds history away by default.
        s.origin = crate::model::Origin::Discovered;
        s.links
            .push(Link::from_url("https://github.com/o/api/pull/123", LinkSource::Provider).unwrap());
        s
    }

    fn app_with(dir: &tempfile::TempDir, sessions: Vec<Session>) -> App {
        let mut app = App::load(&Paths::at(dir.path()));
        app.let_attach(Provider::Claude);
        app.apply_discovery(
            Provider::Claude,
            Ok(Discovery {
                sessions,
                scope_note: "live jobs".into(),
                complete: true,
            }),
        );
        app
    }

    fn render(app: &App, width: u16, height: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|f| draw(f, app)).unwrap();
        terminal
            .backend()
            .buffer()
            .content()
            .chunks(width as usize)
            .map(|row| row.iter().map(|c| c.symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn the_delete_dialog_names_the_session_and_keeps_its_keys_on_screen() {
        let dir = tempfile::tempdir().unwrap();
        let long = "refactor the session loader so that ".repeat(5);
        let mut app = app_with(&dir, vec![session("a", &long, RuntimeState::Idle)]);
        app.mode = crate::app::Mode::DeleteDialog {
            key: SessionKey::new(Provider::Claude, "a"),
            live: false,
        };
        let screen = render(&app, 80, 24);
        assert!(screen.contains("refactor the session loader"), "{screen}");
        assert!(screen.contains("Claude"), "{screen}");
        assert!(screen.contains("Enter: delete   Esc: back"), "{screen}");
        // However the lines wrap, the last one, naming the keys, is drawn to
        // its last word.
        for width in 20..=200 {
            let screen = render(&app, width, 40);
            assert!(screen.contains("prompt)"), "{width} columns:\n{screen}");
        }
        // A terminal too short for the dialog cuts it instead of panicking.
        for height in 1..=3 {
            render(&app, 40, height);
        }
    }

    /// Codex's stop only interrupts a turn, and its delete does not stop
    /// anything first, so the dialog does not promise a stop for it.
    #[test]
    fn the_delete_dialog_says_a_running_codex_session_is_not_stopped_first() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with(&dir, vec![session("a", "x", RuntimeState::Running)]);
        let claude = render_delete(&mut app, Provider::Claude);
        assert!(claude.contains("stopped first"), "{claude}");
        let codex = render_delete(&mut app, Provider::Codex);
        assert!(codex.contains("without being interrupted"), "{codex}");
        assert!(!codex.contains("stopped first"), "{codex}");
    }

    fn render_delete(app: &mut App, provider: Provider) -> String {
        app.mode = crate::app::Mode::DeleteDialog {
            key: SessionKey::new(provider, "a"),
            live: true,
        };
        render(app, 120, 30)
    }

    /// A shell that has not drawn anything yet says so. Starting one costs
    /// whatever the user's configuration costs — seconds, where `direnv`
    /// sources a nix dev shell — and an empty box in the meantime reads as
    /// broken rather than busy.
    #[tokio::test]
    async fn a_shell_that_has_not_drawn_yet_says_it_is_starting() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with(&dir, vec![]);
        app.shell_cwd = dir.path().to_path_buf();
        app.input_mode = crate::app::InputMode::Shell;
        app.open_shell(std::path::Path::new("/bin/sh"), 8, 96, || {});
        if app.pty.is_none() {
            eprintln!("no pty available here; skipping");
            return;
        }

        // Drawn before the shell has had time to write: spawning a process
        // takes milliseconds and this render takes microseconds.
        let drawn = render(&app, 100, 30);
        assert!(drawn.contains("starting /bin/sh"), "{drawn}");

        // And it is replaced by the shell itself once there is a prompt.
        for _ in 0..100 {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            let now = render(&app, 100, 30);
            if !now.contains("starting /bin/sh") {
                return;
            }
        }
        panic!("the starting line never gave way to the shell");
    }

    /// The text area holds the shell's own screen: the command's output,
    /// and on the bottom row the shell's prompt, where agnt's would be.
    #[tokio::test]
    async fn the_text_area_holds_the_shell_and_what_it_printed() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with(&dir, vec![session("a", "fix a flaky test", RuntimeState::Idle)]);
        app.shell_cwd = dir.path().to_path_buf();
        app.input_mode = crate::app::InputMode::Shell;
        // Sized the way the loop sizes it, so the shell wraps its own output
        // to the box it is actually drawn in.
        let (rows, cols) = shell_area_size(Rect::new(0, 0, 100, 30));
        // A plain, fast shell: this is about the box, not about whose shell
        // ends up in it.
        app.open_shell(std::path::Path::new("/bin/sh"), rows, cols, || {});
        if app.pty.is_none() {
            eprintln!("no pty available here; skipping");
            return;
        }

        // What the shell itself has drawn, which is what the box shows.
        let shell_screen = |app: &App| -> String {
            app.pty
                .as_ref()
                .and_then(|p| p.parser().lock().ok().map(|g| g.screen().contents()))
                .unwrap_or_default()
        };

        // Wait for the shell's own prompt before typing, as a user would:
        // keys sent to a shell that has not started yet are echoed by the tty
        // rather than by the shell, and land somewhere else.
        for _ in 0..200 {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            if !shell_screen(&app).trim().is_empty() {
                break;
            }
        }
        app.pty.as_mut().unwrap().send(b"echo shell-canary\r");

        // Wait for the output, not merely the echo of what was typed.
        for _ in 0..200 {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            if shell_screen(&app).lines().any(|l| l.trim() == "shell-canary") {
                break;
            }
        }
        let drawn = render(&app, 100, 30);
        assert!(
            drawn.lines().any(|l| l.trim() == "shell-canary"),
            "the shell's output never reached the text area\n{drawn}"
        );
        // The list is still there above it, and agnt's own prompt is not.
        assert!(has(&drawn, "fix a flaky test"), "{drawn}");
        assert!(!drawn.contains("Describe a task for a new session"), "{drawn}");
        assert!(drawn.contains("shift-tab back to the list"), "{drawn}");

        // The shell sits in one box where the task prompt's box was, not in a
        // pane of its own: two rules, the same as task mode.
        let lines: Vec<&str> = drawn.lines().collect();
        let rules: Vec<usize> = lines
            .iter()
            .enumerate()
            .filter(|(_, l)| l.starts_with("───"))
            .map(|(i, _)| i)
            .collect();
        assert_eq!(rules.len(), 2, "expected one box, got {rules:?}\n{drawn}");

        // The box is as tall as the shell is using: the prompt is its last
        // row and there is no blank space padding it out.
        let (top, bottom) = (rules[0], rules[1]);
        assert!(
            !lines[bottom - 1].trim().is_empty(),
            "the prompt is not on the box's last row\n{drawn}"
        );
        for line in &lines[top + 1..bottom] {
            assert!(!line.trim().is_empty(), "the box has blank rows\n{drawn}");
        }
        // The height follows the content rather than being a fixed block of
        // mostly-blank rows. How many rows a shell uses for a prompt is the
        // shell's business, so the bound is the cap, not an exact number.
        let content_rows = bottom - top - 1;
        assert!(
            (1..=shell_rows_cap(30)).contains(&(content_rows as u16)),
            "box is {content_rows} rows, outside 1..={}\n{drawn}",
            shell_rows_cap(30)
        );
    }

    /// Wide characters occupy two cells and column padding varies with the
    /// terminal size, so compare on the text with all spaces removed.
    fn has(rendered: &str, needle: &str) -> bool {
        fn squeeze(s: &str) -> String {
            s.chars()
                // Whitespace is layout, and so is everything decorative: the
                // bubble caps and marks, which live in the private use area,
                // and the hairline that carries a heading across. What is
                // left is the text, which is what these assertions are about.
                .filter(|c| !c.is_whitespace() && !('\u{e000}'..='\u{f8ff}').contains(c) && *c != '\u{2500}')
                .collect()
        }
        squeeze(rendered).contains(&squeeze(needle))
    }

    #[test]
    fn the_status_view_draws_a_card_per_session() {
        let dir = tempfile::tempdir().unwrap();
        let app = app_with(
            &dir,
            vec![
                session("a", "Fix the auth handler", RuntimeState::WaitingApproval),
                session("b", "Tidy up the README", RuntimeState::Idle),
            ],
        );
        let out = render(&app, 120, 24);
        assert!(has(&out, "Needs you 1"), "{out}");
        assert!(has(&out, "Fix the auth handler"), "{out}");
        assert!(has(&out, "PR #123"), "{out}");
        // The second line qualifies the first: agent, state in words, place.
        for needle in ["Claude", "Needs approval", "api"] {
            assert!(has(&out, needle), "{needle} missing in\n{out}");
        }
        assert!(has(&out, "Idle 1"), "{out}");
    }

    /// A heading is carried across to whatever sits on its right, so a group
    /// says how far it reaches instead of floating above its rows.
    #[test]
    fn a_heading_is_carried_across_by_a_rule() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with(
            &dir,
            vec![session(
                "a",
                "Fix the auth handler",
                RuntimeState::WaitingApproval,
            )],
        );

        let out = render(&app, 120, 24);
        let heading = out.lines().find(|l| has(l, "Needs you")).unwrap();
        assert!(heading.contains('\u{2500}'), "{heading:?}");
        // It reaches the right-hand side rather than stopping short.
        assert!(heading.trim_end().width() > 100, "{heading:?}");

        // In the repository view it stops at the tally instead of the edge,
        // which is what ties the count to the name.
        app.view = crate::model::View::Repository;
        let out = render(&app, 120, 24);
        let heading = out.lines().find(|l| has(l, "api")).unwrap();
        let rule_end = heading.rfind('\u{2500}').unwrap();
        let tally_at = heading.find('●').unwrap();
        assert!(rule_end < tally_at, "{heading:?}");
    }

    /// The header counts what the list holds in the list's own language: the
    /// same glyph a row wears, in front of the number it belongs to.
    #[test]
    fn the_header_counts_in_glyphs() {
        let dir = tempfile::tempdir().unwrap();
        let app = app_with(
            &dir,
            vec![
                session("a", "Fix the auth handler", RuntimeState::WaitingApproval),
                session("b", "Tidy up the README", RuntimeState::Idle),
            ],
        );
        let out = render(&app, 120, 24);
        let counts = out.lines().find(|l| l.contains("needs you")).unwrap();
        assert!(
            counts.contains(state_glyph(RuntimeState::WaitingApproval)),
            "{counts:?}"
        );
        assert!(
            counts.contains("1 needs you") && counts.contains("1 idle"),
            "{counts:?}"
        );
        // The glyph comes before the count it belongs to.
        assert!(
            counts.find(state_glyph(RuntimeState::WaitingApproval)) < counts.find("1 needs you"),
            "{counts:?}"
        );
    }

    /// A row's second line is plain text with middots.
    ///
    /// It was badges for a while, the same shape the prompt uses, and that is
    /// deliberately reverted: a badge per field, times every row on screen,
    /// turns a list into a field of outlined boxes. The prompt keeps the
    /// shape because it is one line and the place the user acts.
    #[test]
    fn a_rows_second_line_is_plain_text() {
        let dir = tempfile::tempdir().unwrap();
        let app = app_with(
            &dir,
            vec![session(
                "a",
                "Fix the auth handler",
                RuntimeState::WaitingApproval,
            )],
        );
        let v = app
            .rows()
            .iter()
            .find_map(|r| match r {
                ListRow::Session(v) => Some(v.clone()),
                _ => None,
            })
            .expect("a session row");

        let line = meta_line(&v, 120, chrono::Utc::now(), false, None);
        let text: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(text.contains("Claude · Needs approval · api"), "{text:?}");

        // No caps, no marks, no fill: nothing with an edge on it, and nothing
        // that needs a font the terminal may not have.
        assert!(
            !text.chars().any(|c| ('\u{e000}'..='\u{f8ff}').contains(&c)),
            "{text:?}"
        );
        assert!(
            line.spans.iter().all(|s| s.style.bg.is_none()),
            "{:?}",
            line.spans
        );

        // The prompt, by contrast, keeps the bubbles and their fill.
        let prompt = prompt_prefix(&app, 100, Skin::Bubbles);
        assert!(
            prompt.iter().any(|s| s.style.bg == Some(bubbles::FILL)),
            "{prompt:?}"
        );
    }

    #[test]
    fn the_repository_view_draws_one_line_and_a_tally() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with(
            &dir,
            vec![
                session("a", "Fix the auth handler", RuntimeState::WaitingApproval),
                session("b", "Tidy up the README", RuntimeState::Idle),
            ],
        );
        app.view = crate::model::View::Repository;
        let out = render(&app, 120, 24);
        assert!(has(&out, "api 2"), "{out}");
        assert!(has(&out, "● 1  * 0  ○ 1  · 0"), "{out}");
        assert!(has(&out, "Fix the auth handler"), "{out}");
        // One line each, so the card's second line is gone.
        assert!(!has(&out, "Claude · Needs approval · api"), "{out}");
    }

    /// Groups have to read as separate sections, so every heading but the
    /// first carries a blank line above it.
    #[test]
    fn groups_are_separated_by_a_blank_line() {
        let dir = tempfile::tempdir().unwrap();
        let app = app_with(
            &dir,
            vec![
                session("a", "Fix the auth handler", RuntimeState::WaitingApproval),
                session("b", "Tidy up the README", RuntimeState::Idle),
            ],
        );
        let out = render(&app, 120, 24);
        let lines: Vec<&str> = out.lines().collect();

        let heading = |needle: &str| {
            lines
                .iter()
                .position(|l| has(l, needle))
                .unwrap_or_else(|| panic!("no heading {needle} in\n{out}"))
        };
        let first = heading("Needs you");
        let second = heading("Idle 1");

        // A heading stands off from its rows by one blank line.
        assert!(lines[first + 1].trim().is_empty(), "{out}");
        assert!(!lines[first + 2].trim().is_empty(), "{out}");
        // The next section is preceded by a blank line.
        assert!(lines[second - 1].trim().is_empty(), "{out}");
        assert!(second > first + 2, "{out}");
    }

    /// The header, the prompt and the footer share a left margin equal to the
    /// list's gutter, so nothing sits flush against the terminal's edge.
    #[test]
    fn the_chrome_shares_the_gutter_margin() {
        let dir = tempfile::tempdir().unwrap();
        let app = app_with(&dir, vec![session("a", "x", RuntimeState::Idle)]);
        let out = render(&app, 120, 24);
        for needle in ["agnt", "Describe a task", "? for shortcuts"] {
            let line = out.lines().find(|l| l.contains(needle)).unwrap();
            assert!(line.starts_with("  "), "{needle:?} is flush left:\n{out}");
        }
    }

    /// The prompt is fenced off by a rule, so it does not read as another
    /// row of the list.
    #[test]
    fn the_compose_bar_is_ruled_off_from_the_list() {
        let dir = tempfile::tempdir().unwrap();
        let app = app_with(
            &dir,
            vec![session("a", "Fix the auth handler", RuntimeState::Idle)],
        );
        let out = render(&app, 120, 24);
        let prompt = out
            .lines()
            .position(|l| l.contains("Describe a task"))
            .unwrap_or_else(|| panic!("no prompt in\n{out}"));
        let rule = |offset: isize| {
            let i = (prompt as isize + offset) as usize;
            let line: &str = out.lines().nth(i).unwrap();
            assert!(
                line.chars().all(|c| c == '\u{2500}'),
                "expected a rule at {offset:+}, got {line:?}\n{out}"
            );
        };
        // The prompt is a box: a rule above the text and another below it, so
        // it never reads as one more row of the list.
        rule(-1);
        rule(1);
    }

    /// The prompt says where the task is going, in front of the task: which
    /// agent will take it and which directory it starts in. Both used to sit
    /// on a line of their own underneath.
    #[test]
    fn the_prompt_says_which_agent_and_where_before_the_task() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with(&dir, vec![]);
        app.shell_cwd = std::path::PathBuf::from("/tmp/some/checkout");

        let line_with = |app: &App, needle: &str| -> String {
            render(app, 100, 24)
                .lines()
                .find(|l| l.contains(needle))
                .unwrap_or_else(|| panic!("no {needle:?} in\n{}", render(app, 100, 24)))
                .to_string()
        };

        let empty = line_with(&app, "Describe a task");
        assert!(empty.contains("Claude"), "{empty}");
        assert!(empty.contains("/tmp/some/checkout"), "{empty}");
        // Both come before the text, not after it.
        let text_at = empty.find("Describe a task");
        assert!(
            empty.find("Claude") < text_at && empty.find("/tmp/some/checkout") < text_at,
            "{empty}"
        );

        // The agent follows Tab, since that is what Enter will start.
        app.draft.provider = Provider::Codex;
        app.draft.buffer = "fix the billing test".into();
        let typed = line_with(&app, "fix the billing test");
        assert!(typed.contains("Codex") && !typed.contains("Claude"), "{typed}");
        assert!(
            typed.find("/tmp/some/checkout") < typed.find("fix the billing test"),
            "{typed}"
        );

        // And it is one line: the box is a rule, the prompt, a rule.
        let out = render(&app, 100, 24);
        let at = out
            .lines()
            .position(|l| l.contains("fix the billing test"))
            .unwrap();
        for offset in [at - 1, at + 1] {
            let rule: &str = out.lines().nth(offset).unwrap();
            assert!(rule.chars().all(|c| c == '\u{2500}'), "{rule:?}\n{out}");
        }
    }

    /// The bubbles are `bubblesextra`'s: a rounded cap, the content on the
    /// fill, a rounded cap, one pill per thing the prompt has to say.
    #[test]
    fn the_prompt_is_drawn_as_bubbles() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with(&dir, vec![]);
        app.shell_cwd = std::path::PathBuf::from("/tmp/some/checkout");

        let spans = prompt_prefix(&app, 100, Skin::Bubbles);
        let line: String = spans.iter().map(|s| s.content.as_ref()).collect();

        // Two pills, so two of each cap, and the folder mark in the second.
        assert_eq!(line.matches(bubbles::LEFT).count(), 2, "{line:?}");
        assert_eq!(line.matches(bubbles::RIGHT).count(), 2, "{line:?}");
        assert!(line.contains(bubbles::FOLDER), "{line:?}");
        assert!(line.contains("Claude") && line.contains("/tmp/some/checkout"));

        // The caps are the fill colour against the terminal's own background,
        // which is what makes the fill read as a rounded pill rather than a
        // rectangle. Getting this wrong is invisible in a text dump.
        let caps: Vec<&Span> = spans
            .iter()
            .filter(|s| s.content == bubbles::LEFT || s.content == bubbles::RIGHT)
            .collect();
        assert_eq!(caps.len(), 4);
        for cap in caps {
            assert_eq!(cap.style.fg, Some(bubbles::FILL), "{cap:?}");
            assert_eq!(cap.style.bg, None, "a cap must not be filled: {cap:?}");
        }
        // And the content between them is.
        let filled = spans.iter().filter(|s| s.style.bg == Some(bubbles::FILL));
        assert_eq!(filled.count(), 2);
    }

    /// Every glyph in the prompt is one cell wide, or every column after it
    /// is out by one. This caught a bad glyph choice once already.
    #[test]
    fn every_prompt_glyph_is_one_cell() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with(&dir, vec![]);
        app.draft.provider = Provider::Codex;
        for style in [Skin::Bubbles, Skin::Plain] {
            let spans = prompt_prefix(&app, 100, style);
            for span in &spans {
                for c in span.content.chars() {
                    assert_eq!(
                        unicode_width::UnicodeWidthChar::width(c),
                        Some(1),
                        "U+{:04X} in {style:?} is not one cell",
                        c as u32
                    );
                }
            }
        }
    }

    /// A terminal without a Nerd Font would draw the caps as blank boxes, and
    /// that cannot be detected from in here — so it is a choice, and the
    /// plain prompt has to keep working.
    #[test]
    fn the_plain_prompt_has_no_nerd_font_glyphs() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with(&dir, vec![]);
        app.shell_cwd = std::path::PathBuf::from("/tmp/some/checkout");

        let spans = prompt_prefix(&app, 100, Skin::Plain);
        let line: String = spans.iter().map(|s| s.content.as_ref()).collect();
        for glyph in [bubbles::LEFT, bubbles::RIGHT, bubbles::FOLDER] {
            assert!(!line.contains(glyph), "{line:?}");
        }
        // No private-use characters of any kind, and nothing filled.
        assert!(
            !line.chars().any(|c| ('\u{e000}'..='\u{f8ff}').contains(&c)),
            "{line:?}"
        );
        assert!(spans.iter().all(|s| s.style.bg.is_none()));
        // It still says the same things.
        assert!(line.contains("Claude") && line.contains("/tmp/some/checkout"));
        // And nothing stands between the directory and the task but a space.
        assert!(line.ends_with("  "), "{line:?}");
    }

    /// The box is sized by the wrapper that draws it.
    ///
    /// The height used to be estimated by packing characters into the width,
    /// while ratatui breaks on word boundaries — so a task whose words fell
    /// the wrong way was drawn into a box a row too short, and the line the
    /// user was typing went missing.
    #[test]
    fn the_prompt_box_fits_what_it_wraps_to() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with(&dir, vec![]);
        app.shell_cwd = std::path::PathBuf::from("/tmp/checkout");

        // Two words too long to share a line with the prefix or with each
        // other. Packing characters into the width says two rows; breaking on
        // words needs three, because the prefix's line ends up mostly empty.
        let (first, second) = ("a".repeat(35), "b".repeat(35));
        app.draft.buffer = format!("{first} {second}");
        let out = render(&app, 70, 24);

        // Both survive: nothing was clipped off the bottom of the box.
        assert!(out.contains(&first), "the first word was clipped\n{out}");
        assert!(out.contains(&second), "the second word was clipped\n{out}");
        // The old estimate said two rows for this — 105 characters over a
        // 66-column line — where the wrapper needs three, and the second word
        // was drawn outside the box and lost.
        let rules: Vec<usize> = out
            .lines()
            .enumerate()
            .filter(|(_, l)| !l.is_empty() && l.chars().all(|c| c == '\u{2500}'))
            .map(|(i, _)| i)
            .collect();
        let words: Vec<usize> = out
            .lines()
            .enumerate()
            .filter(|(_, l)| l.contains(&first) || l.contains(&second))
            .map(|(i, _)| i)
            .collect();
        assert_eq!(words.len(), 2, "{out}");
        // Both inside the box rather than spilling past its lower rule.
        let (top, bottom) = (rules[0], rules[1]);
        assert!(
            words.iter().all(|w| (top..bottom).contains(w)),
            "the prompt spilled out of its box\n{out}"
        );
    }

    /// A directory long enough to crowd out the task is shortened, keeping
    /// the components that say which checkout it is.
    #[test]
    fn a_long_directory_gives_way_to_the_task() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with(&dir, vec![]);
        app.shell_cwd =
            std::path::PathBuf::from("/Users/someone/src/github.com/an-org/a-long-repository-name");

        let wide = render(&app, 120, 24);
        let wide_line = wide.lines().find(|l| l.contains("Claude")).unwrap();
        assert!(wide_line.contains("a-long-repository-name"), "{wide_line}");

        let narrow = render(&app, 60, 24);
        let narrow_line = narrow.lines().find(|l| l.contains("Claude")).unwrap();
        assert!(narrow_line.contains('\u{2026}'), "{narrow_line}");
        // The tail is kept: it is what says which checkout this is.
        assert!(narrow_line.contains("a-long-repository-name"), "{narrow_line}");
    }

    /// A wide terminal puts the selected session's conversation beside the
    /// list, newest turn at the bottom; a narrow one leaves the list alone.
    #[test]
    fn a_wide_terminal_shows_the_conversation_beside_the_list() {
        use crate::transcript::Turn;
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with(
            &dir,
            vec![session("a", "Fix the auth handler", RuntimeState::Running)],
        );
        let key = app.selected.clone().unwrap();
        let reply = |text: String| Turn::new(Role::Assistant, text);
        let mut turns = vec![Turn::new(Role::User, "the oldest question")];
        turns.extend((0..30).map(|i| reply(format!("filler reply {i}"))));
        turns.push(reply("Fixed it.".into()));
        app.conversations.insert(key, turns);

        let out = render(&app, 140, 30);
        assert!(has(&out, "Fixed it."), "{out}");
        assert!(
            !has(&out, "the oldest question"),
            "older turns scroll off the top\n{out}"
        );
        assert!(has(&out, "Fix the auth handler"), "{out}");

        let narrow = render(&app, 120, 30);
        assert!(!has(&narrow, "Fixed it."), "{narrow}");
    }

    /// The wheel over the conversation scrolls it and leaves the selection
    /// alone; over the list it moves the selection. Turns read meanwhile wait
    /// until the user is back at the newest one.
    #[test]
    fn the_wheel_scrolls_the_conversation_only_when_over_it() {
        use crate::app::AppEvent;
        use crate::transcript::Turn;
        use crossterm::event::{Event, KeyModifiers, MouseEvent, MouseEventKind};
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with(
            &dir,
            vec![
                session("a", "First", RuntimeState::Running),
                session("b", "Second", RuntimeState::Running),
            ],
        );
        let key = app.selected.clone().unwrap();
        let turns = |n: usize| -> Vec<Turn> {
            (0..n)
                .map(|i| Turn::new(Role::Assistant, format!("reply {i:02}")))
                .collect()
        };
        assert_eq!(app.take_conversation_request(), Some(key.clone()));
        app.conversations.insert(key.clone(), turns(30));
        let wheel = |app: &mut App, kind, column, times| {
            for _ in 0..times {
                app.handle_event(Event::Mouse(MouseEvent {
                    kind,
                    column,
                    row: 10,
                    modifiers: KeyModifiers::NONE,
                }));
            }
            render(app, 140, 30)
        };
        let (up, down) = (MouseEventKind::ScrollUp, MouseEventKind::ScrollDown);
        let out = render(&app, 140, 30);
        assert!(has(&out, "reply 29") && !has(&out, "newer below"), "{out}");

        // Far past the oldest turn, which stays at the top.
        let out = wheel(&mut app, up, 100, 200);
        assert_eq!(app.selected.as_ref(), Some(&key));
        assert!(has(&out, "reply 00") && has(&out, "newer below"), "{out}");

        // A read that lands now does not move the text, and none is started.
        app.absorb(AppEvent::Conversed {
            key: key.clone(),
            result: Ok(turns(31)),
        });
        assert_eq!(render(&app, 140, 30), out);
        assert_eq!(app.take_conversation_request(), None);

        // The overshoot was clamped, so one step down already moves.
        assert_ne!(wheel(&mut app, down, 100, 1), out);
        let out = wheel(&mut app, down, 100, 200);
        assert!(has(&out, "reply 29") && !has(&out, "newer below"), "{out}");
        assert_eq!(app.selected.as_ref(), Some(&key));
        assert_eq!(app.take_conversation_request(), Some(key.clone()));

        // Over the list it moves the selection; the next conversation starts
        // at its newest turn.
        wheel(&mut app, up, 100, 3);
        wheel(&mut app, down, 5, 1);
        assert_ne!(app.selected.as_ref(), Some(&key));
        let out = wheel(&mut app, up, 5, 1);
        assert_eq!(app.selected.as_ref(), Some(&key));
        assert!(has(&out, "reply 29"), "{out}");

        // Too narrow for the panel, the same spot is the list.
        wheel(&mut app, up, 100, 1);
        let _ = render(&app, 120, 30);
        app.handle_event(Event::Mouse(MouseEvent {
            kind: down,
            column: 100,
            row: 10,
            modifiers: KeyModifiers::NONE,
        }));
        assert_ne!(app.selected.as_ref(), Some(&key));
    }

    /// Tool calls are one dim line each, the last few of a run shown and the
    /// rest counted; a failed one is marked. A message carries its time.
    #[test]
    fn tool_calls_are_folded_and_messages_carry_their_time() {
        use chrono::TimeZone;
        let now = chrono::Local.with_ymd_and_hms(2026, 12, 15, 18, 0, 0).unwrap();
        let at = |h| {
            Some(
                chrono::Local
                    .with_ymd_and_hms(2026, 12, 15, h, 5, 0)
                    .unwrap()
                    .to_utc(),
            )
        };
        let tool = |s: &str, failed| Turn {
            failed,
            ..Turn::new(Role::Tool, s)
        };
        let turns = vec![
            Turn {
                at: at(9),
                ..Turn::new(Role::User, "fix it")
            },
            tool("Read a.rs", false),
            tool("Bash cargo build", true),
            tool("Read b.rs", false),
            tool("Edit b.rs", false),
            tool("Bash cargo test", false),
            Turn::new(Role::Assistant, "Fixed."),
        ];
        let text: Vec<String> = conversation_lines(&turns, "Claude", 60, now)
            .iter()
            .map(|l| l.to_string())
            .collect();
        assert_eq!(
            text,
            [
                "",
                "you  09:05",
                "fix it",
                "  … 2 earlier tool calls, 1 failed",
                "  › Read b.rs",
                "  › Edit b.rs",
                "  › Bash cargo test",
                "",
                "Claude",
                "Fixed.",
            ]
        );
        let one = conversation_lines(&turns[1..5], "Claude", 60, now);
        assert_eq!(one[0].to_string(), "  … 1 earlier tool call");
        let failed = conversation_lines(&turns[1..3], "Claude", 60, now);
        assert_eq!(failed[1].to_string(), "  ✗ Bash cargo build");

        assert_eq!(turn_time(at(9).unwrap(), now), "09:05");
        let earlier = chrono::Local
            .with_ymd_and_hms(2026, 12, 3, 9, 5, 0)
            .unwrap()
            .to_utc();
        assert_eq!(turn_time(earlier, now), "Dec 3 09:05");
    }

    /// A session waiting on the user says so on the pane's bottom line,
    /// under the newest turn.
    #[test]
    fn a_waiting_session_pins_what_it_needs_to_the_bottom() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with(&dir, vec![session("a", "Fix it", RuntimeState::WaitingInput)]);
        let key = app.selected.clone().unwrap();
        app.conversations.insert(
            key,
            (0..30)
                .map(|i| Turn::new(Role::Assistant, format!("reply {i:02}")))
                .collect(),
        );
        let out = render(&app, 140, 30);
        let lines: Vec<&str> = out.lines().collect();
        let pin = lines
            .iter()
            .position(|l| l.contains("Waiting for your answer · Enter to attach"))
            .unwrap_or_else(|| panic!("{out}"));
        let newest = lines.iter().position(|l| l.contains("reply 29")).unwrap();
        assert_eq!(newest + 1, pin, "{out}");

        let app = app_with(&dir, vec![session("a", "Fix it", RuntimeState::Running)]);
        assert!(!has(&render(&app, 140, 30), "Enter to attach"));
    }

    #[test]
    fn a_narrow_terminal_still_shows_state_and_title() {
        let dir = tempfile::tempdir().unwrap();
        let app = app_with(
            &dir,
            vec![session("a", "Fix the auth handler", RuntimeState::Running)],
        );
        let out = render(&app, 60, 20);
        assert!(has(&out, "Working"), "{out}");
        assert!(has(&out, "Fix the auth handler"), "{out}");
        assert!(has(&out, "/Users/me/src/api"), "{out}");
    }

    #[test]
    fn stale_row_shows_last_known_state() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with(&dir, vec![session("a", "x", RuntimeState::Running)]);
        app.apply_discovery(
            Provider::Claude,
            Err(crate::providers::AdapterError::Timeout {
                command: "claude".into(),
                timeout_ms: 1,
            }),
        );
        let out = render(&app, 120, 24);
        assert!(has(&out, "Unknown (Working)"), "{out}");
    }

    /// Each provider has a mark on the title line, so a Claude session and a
    /// Codex session can be told apart without reading the line below.
    #[test]
    fn the_title_line_carries_the_provider_mark() {
        let dir = tempfile::tempdir().unwrap();
        let mut codex = session("c", "Investigate a flaky test", RuntimeState::Running);
        codex.key = SessionKey::new(Provider::Codex, "c");
        let app = app_with(
            &dir,
            vec![session("a", "Fix the auth handler", RuntimeState::Idle), codex],
        );
        let out = render(&app, 120, 24);
        let claude = out.lines().find(|l| l.contains("Fix the auth handler")).unwrap();
        let codex = out
            .lines()
            .find(|l| l.contains("Investigate a flaky test"))
            .unwrap();
        assert!(claude.contains("◆"), "{claude:?}");
        assert!(!claude.contains("▲"), "{claude:?}");
        assert!(codex.contains("▲"), "{codex:?}");
        assert!(!codex.contains("◆"), "{codex:?}");

        // The compact view carries it in the agent column.
        let mut app = app;
        app.view = crate::model::View::Repository;
        let out = render(&app, 120, 24);
        assert!(has(&out, "◆ Claude"), "{out}");
        assert!(has(&out, "▲ Codex"), "{out}");
    }

    /// A click on a row selects that session, also once the list has
    /// scrolled to keep the selection in view.
    #[test]
    fn a_click_selects_the_row_under_it() {
        use crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
        let dir = tempfile::tempdir().unwrap();
        let titles: Vec<String> = (0..12).map(|i| format!("Task number {i:02}")).collect();
        let mut app = app_with(
            &dir,
            titles
                .iter()
                .enumerate()
                .map(|(i, t)| session(&format!("s{i:02}"), t, RuntimeState::Idle))
                .collect(),
        );
        let click = |app: &mut App, out: &str, title: &str| {
            let row = out.lines().position(|l| l.contains(title)).unwrap() as u16;
            app.handle_event(crossterm::event::Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 5,
                row,
                modifiers: KeyModifiers::NONE,
            }));
        };
        let selected_title = |app: &App| app.selected_view().unwrap().title().0;

        let out = render(&app, 100, 24);
        let second = titles
            .iter()
            .find(|t| has(&out, t) && Some(*t) != Some(&selected_title(&app)))
            .unwrap();
        click(&mut app, &out, second);
        assert_eq!(&selected_title(&app), second);

        // Scroll to the far end, then click a row the scroll brought in.
        for _ in 0..30 {
            app.handle_event(crossterm::event::Event::Mouse(MouseEvent {
                kind: MouseEventKind::ScrollDown,
                column: 0,
                row: 0,
                modifiers: KeyModifiers::NONE,
            }));
            let _ = render(&app, 100, 24);
        }
        let out = render(&app, 100, 24);
        let current = selected_title(&app);
        let other = titles
            .iter()
            .rev()
            .find(|t| has(&out, t) && **t != current)
            .unwrap();
        click(&mut app, &out, other);
        assert_eq!(&selected_title(&app), other);
    }

    /// Every row keeps its place as the cursor moves. Only the cursor moves.
    #[test]
    fn rows_do_not_move_when_the_cursor_does() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with(
            &dir,
            vec![
                session("a", "First", RuntimeState::Idle),
                session("b", "Second", RuntimeState::Idle),
                session("c", "Third", RuntimeState::Idle),
            ],
        );
        let positions = |app: &App| -> Vec<usize> {
            let out = render(app, 120, 30);
            ["First", "Second", "Third"]
                .iter()
                .map(|t| out.lines().position(|l| l.contains(t)).unwrap())
                .collect()
        };
        app.selected = Some(SessionKey::new(Provider::Claude, "a"));
        let on_first = positions(&app);
        app.selected = Some(SessionKey::new(Provider::Claude, "c"));
        let on_third = positions(&app);
        assert_eq!(on_first, on_third);
    }

    /// A live row's uncommitted work shows on its card, and in the repository
    /// view, whose rows have no room for it, on the footer for the selected
    /// session.
    #[test]
    fn uncommitted_work_shows_on_the_card_and_the_footer() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with(
            &dir,
            vec![session("a", "Fix the auth handler", RuntimeState::Running)],
        );
        app.selected = Some(SessionKey::new(Provider::Claude, "a"));
        for cwd in app.workspaces_due(std::time::Instant::now()) {
            app.handle_app_event(crate::app::AppEvent::WorkspaceRead {
                cwd,
                git: Ok(Some(crate::model::Workspace {
                    branch: Some("feat".into()),
                    changes: crate::model::Changes::Counted {
                        files: 3,
                        lines: Some((120, 8)),
                        untracked: 1,
                    },
                })),
                took: std::time::Duration::from_millis(5),
            });
        }
        let label = "3 files +120 -8, 1 untracked";
        let out = render(&app, 120, 24);
        assert_eq!(out.matches(label).count(), 1, "{out}");
        assert!(has(&out, "api / feat"), "{out}");
        app.view = crate::model::View::Repository;
        let out = render(&app, 120, 24);
        assert_eq!(out.matches(label).count(), 1, "{out}");
    }

    fn asking(app: &mut App, command: &str) {
        let (tx, rx) = tokio::sync::oneshot::channel();
        std::mem::forget(rx);
        let request = crate::approval::Request {
            provider: Provider::Claude,
            session_id: "a".into(),
            tool_name: "Bash".into(),
            tool_input: serde_json::json!({ "command": command }),
        };
        app.absorb(crate::app::AppEvent::Approval(crate::approval::Event::Asked(
            crate::approval::Pending::new(1, request, tx, None),
        )));
    }

    #[test]
    fn a_permission_request_shows_on_its_row_and_in_its_dialog() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with(
            &dir,
            vec![session("a", "Fix the auth handler", RuntimeState::Running)],
        );
        app.selected = Some(SessionKey::new(Provider::Claude, "a"));
        asking(&mut app, "cargo test\u{202e}");
        let out = render(&app, 120, 24);
        assert!(has(&out, "Needs approval: Bash cargo test"), "{out}");
        assert!(has(&out, "enter to answer its permission request"), "{out}");

        app.mode = crate::app::Mode::Approval { id: 1 };
        let out = render(&app, 120, 24);
        assert!(has(&out, "It asks to use Bash:"), "{out}");
        assert!(has(&out, "cargo test<U+202E>"), "{out}");
        assert!(
            has(
                &out,
                "y: allow   n: deny   Enter: answer in the session   Esc: back"
            ),
            "{out}"
        );
        assert!(approval_fits(&app, 1, Rect::new(0, 0, 120, 24)));
    }

    #[test]
    fn a_wide_command_is_wrapped_and_still_shown_whole() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with(&dir, vec![session("a", "Fix it", RuntimeState::Running)]);
        app.selected = Some(SessionKey::new(Provider::Claude, "a"));
        asking(&mut app, &format!("echo {} && rm -rf ~/secret", "x".repeat(250)));
        app.mode = crate::app::Mode::Approval { id: 1 };
        let out = render(&app, 100, 24);
        assert!(has(&out, "rm -rf ~/secret"), "{out}");
        assert!(has(&out, "y: allow"), "{out}");
        assert!(approval_fits(&app, 1, Rect::new(0, 0, 100, 24)));
    }

    #[test]
    fn a_long_request_keeps_the_keys_on_a_short_screen() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with(&dir, vec![session("a", "Fix it", RuntimeState::Running)]);
        app.selected = Some(SessionKey::new(Provider::Claude, "a"));
        let script: Vec<String> = (0..40).map(|i| format!("echo {i}")).collect();
        asking(&mut app, &script.join("\n"));
        app.mode = crate::app::Mode::Approval { id: 1 };
        let out = render(&app, 100, 16);
        assert!(has(&out, "n: deny   Enter: answer in the session"), "{out}");
        assert!(!has(&out, "y: allow"), "{out}");
        assert!(has(&out, "more lines"), "{out}");
        assert!(has(&out, "cannot be allowed from agnt"), "{out}");
        assert!(!approval_fits(&app, 1, Rect::new(0, 0, 100, 16)));
        // The same request fits a taller screen.
        let out = render(&app, 100, 60);
        assert!(has(&out, "echo 39"), "{out}");
        assert!(approval_fits(&app, 1, Rect::new(0, 0, 100, 60)));
    }

    /// The selected session's details sit on one fixed footer line, below
    /// the prompt, not on the row.
    #[test]
    fn the_selected_details_are_on_a_fixed_footer_line() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with(
            &dir,
            vec![
                session("a", "Fix the auth handler", RuntimeState::WaitingApproval),
                session("b", "Tidy up the README", RuntimeState::Idle),
            ],
        );
        app.selected = Some(SessionKey::new(Provider::Claude, "a"));
        let out = render(&app, 120, 24);
        let lines: Vec<&str> = out.lines().collect();

        let detail = lines
            .iter()
            .position(|l| l.contains("/Users/me/src/api"))
            .unwrap();
        let prompt = lines.iter().position(|l| l.contains("Describe a task")).unwrap();
        let title = lines
            .iter()
            .position(|l| l.contains("Fix the auth handler"))
            .unwrap();
        assert!(detail > prompt, "detail should be below the prompt\n{out}");
        assert!(detail > title, "{out}");
        assert_eq!(
            lines.iter().filter(|l| l.contains("/Users/me/src/api")).count(),
            1,
            "{out}"
        );
        assert!(!has(&out, "unclassified"), "{out}");
    }

    /// Moving the cursor must not shuffle the list: the row being left shrinks
    /// by exactly what the row being entered grows by.
    #[test]
    fn the_list_keeps_its_height_as_the_cursor_moves() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with(
            &dir,
            vec![
                session("a", "First", RuntimeState::Idle),
                session("b", "Second", RuntimeState::Idle),
                session("c", "Third", RuntimeState::Idle),
            ],
        );

        let filled = |app: &App| {
            render(app, 120, 30)
                .lines()
                .filter(|l| !l.trim().is_empty())
                .count()
        };

        app.selected = Some(SessionKey::new(Provider::Claude, "a"));
        let with_first = filled(&app);
        app.selected = Some(SessionKey::new(Provider::Claude, "b"));
        let with_second = filled(&app);
        app.selected = Some(SessionKey::new(Provider::Claude, "c"));
        let with_third = filled(&app);

        assert_eq!(with_first, with_second);
        assert_eq!(with_second, with_third);
    }

    /// A long task must stay readable rather than being clipped to one line.
    #[test]
    fn the_input_grows_with_the_task() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with(&dir, vec![session("a", "x", RuntimeState::Idle)]);

        let empty = render(&app, 80, 24);
        let rows_when_empty = empty.lines().filter(|l| l.contains("Describe a task")).count();
        assert_eq!(rows_when_empty, 1);

        app.draft.buffer = "s".repeat(300);
        let full = render(&app, 80, 24);
        let typed_rows = full.lines().filter(|l| l.contains("ssss")).count();
        assert!(typed_rows > 1, "the task should wrap, got one line:\n{full}");
        // It stops growing before it eats the list.
        assert!(typed_rows <= 6, "{full}");
    }

    /// Each line break in the task is its own row, and the caret follows
    /// the last one.
    #[test]
    fn a_multi_line_task_shows_every_line() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with(&dir, vec![session("a", "x", RuntimeState::Idle)]);
        app.draft.buffer = "first line\nsecond line\nthird line".into();
        let out = render(&app, 80, 24);
        let rows: Vec<&str> = out.lines().collect();
        let at = |needle: &str| {
            rows.iter()
                .position(|l| l.contains(needle))
                .unwrap_or_else(|| panic!("{out}"))
        };
        assert_eq!(at("second line"), at("first line") + 1, "{out}");
        assert_eq!(at("third line"), at("second line") + 1, "{out}");
        assert!(rows[at("third line")].contains("third line_"), "{out}");
    }

    /// With the caret on a line break the lines still split where they
    /// should; the caret is not swallowed or turned into a join.
    #[test]
    fn the_caret_on_a_line_break_keeps_the_lines_apart() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with(&dir, vec![session("a", "x", RuntimeState::Idle)]);
        for c in "alpha\nbravo".chars() {
            app.draft.insert(c);
        }
        for _ in 0.."bravo\n".len() {
            app.draft.left();
        }
        let out = render(&app, 80, 24);
        let rows: Vec<&str> = out.lines().collect();
        let at = |needle: &str| {
            rows.iter()
                .position(|l| l.contains(needle))
                .unwrap_or_else(|| panic!("{out}"))
        };
        assert_eq!(at("bravo"), at("alpha") + 1, "{out}");
    }

    /// A task taller than the box keeps the line being typed in view.
    #[test]
    fn a_tall_task_keeps_its_end_in_view() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with(&dir, vec![session("a", "x", RuntimeState::Idle)]);
        app.draft.buffer = (1..=20)
            .map(|i| format!("line{i:02}"))
            .collect::<Vec<_>>()
            .join("\n");
        let out = render(&app, 80, 24);
        assert!(has(&out, "line20_"), "{out}");
        assert!(!has(&out, "line01"), "{out}");
    }

    /// A working provider says nothing; only a failing one is worth a line.
    #[test]
    fn the_footer_is_one_line_until_something_is_wrong() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with(&dir, vec![session("a", "x", RuntimeState::Idle)]);
        let out = render(&app, 120, 24);
        assert!(has(&out, "? for shortcuts"), "{out}");
        assert!(!has(&out, "live jobs"), "{out}");

        app.apply_discovery(
            Provider::Claude,
            Err(crate::providers::AdapterError::Timeout {
                command: "claude".into(),
                timeout_ms: 1,
            }),
        );
        let out = render(&app, 120, 24);
        assert!(has(&out, "timed out"), "{out}");
    }

    #[test]
    fn empty_and_tiny_terminals_do_not_panic() {
        let dir = tempfile::tempdir().unwrap();
        let empty = App::load(&Paths::at(dir.path()));
        assert!(has(&render(&empty, 80, 24), "No sessions"));
        for (w, h) in [(1u16, 1u16), (4, 2), (20, 3), (200, 60)] {
            let app = app_with(&dir, vec![session("a", "x", RuntimeState::Idle)]);
            render(&app, w, h);
        }
    }
}

#[cfg(test)]
mod path_tests {
    use super::short_path;
    use std::path::Path;

    #[test]
    fn home_becomes_tilde_and_short_paths_are_untouched() {
        let home = std::env::var("HOME").unwrap_or_default();
        if !home.is_empty() {
            assert_eq!(short_path(&Path::new(&home).join("src/api")), "~/src/api");
        }
        assert_eq!(short_path(Path::new("/tmp/x")), "/tmp/x");
    }

    #[test]
    fn a_long_path_keeps_its_tail() {
        let p = Path::new("/Users/me/src/github.com/owner/agnt/.claude/worktrees/scaffold");
        let out = short_path(p);
        assert!(out.starts_with('\u{2026}'), "{out}");
        assert!(out.ends_with("scaffold"), "{out}");
        assert!(out.chars().count() <= 41, "{out}");
    }
}
