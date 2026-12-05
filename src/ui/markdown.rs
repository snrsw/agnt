//! Markdown in a conversation turn, turned into styled terminal lines.
//!
//! Assistants answer in markdown, and shown raw it reads as noise: `**` around
//! every key word, tables as rows of pipes. This renders the parts a terminal
//! can show — emphasis, code, headings, lists, quotes, rules and tables — and
//! passes anything else through as its text.
//!
//! Lines are wrapped by the caller's `Paragraph`, except tables, which are
//! laid out here to fit `width` because a wrapped table row is unreadable.
//! A column that does not fit is cut with `…`.

use pulldown_cmark::{Alignment, CodeBlockKind, Event, Options, Parser, Tag, TagEnd};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use super::theme;

/// Inline code and code blocks. A named colour, like the rest of the palette.
fn code() -> Style {
    Style::default().fg(Color::Cyan)
}

/// `text` as lines no wider than `width` where agnt lays them out (tables),
/// and as long as they are otherwise, for the caller to wrap.
pub fn render(text: &str, width: usize) -> Vec<Line<'static>> {
    let options = Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
    let mut r = Renderer::new(width);
    for event in Parser::new_ext(text, options) {
        r.event(event);
    }
    r.flush();
    r.lines
}

struct ListLevel {
    /// The next number of an ordered list; `None` for bullets.
    next: Option<u64>,
}

#[derive(Default)]
struct Table {
    alignments: Vec<Alignment>,
    head: Vec<Vec<Span<'static>>>,
    rows: Vec<Vec<Vec<Span<'static>>>>,
    in_head: bool,
}

struct Renderer {
    width: usize,
    lines: Vec<Line<'static>>,
    /// The line being built.
    cur: Vec<Span<'static>>,
    /// Inline styles in force, innermost last.
    styles: Vec<Style>,
    lists: Vec<ListLevel>,
    /// Indent of each open list item: the width of its marker.
    indents: Vec<usize>,
    /// A marker waiting for the first line of its item.
    marker: Option<String>,
    quote_depth: usize,
    in_code_block: bool,
    /// A block ended; the next one is set off by a blank line.
    need_blank: bool,
    table: Option<Table>,
    /// The cell being built, while inside a table.
    cell: Vec<Span<'static>>,
    /// A link's destination, shown after its text when they differ.
    link: Option<(String, usize)>,
}

impl Renderer {
    fn new(width: usize) -> Self {
        Self {
            width: width.max(1),
            lines: Vec::new(),
            cur: Vec::new(),
            styles: Vec::new(),
            lists: Vec::new(),
            indents: Vec::new(),
            marker: None,
            quote_depth: 0,
            in_code_block: false,
            need_blank: false,
            table: None,
            cell: Vec::new(),
            link: None,
        }
    }

    fn style(&self) -> Style {
        self.styles.iter().fold(Style::default(), |acc, s| acc.patch(*s))
    }

    fn push_text(&mut self, text: String, style: Style) {
        if text.is_empty() {
            return;
        }
        let span = Span::styled(text, style);
        if self.table.is_some() {
            self.cell.push(span);
        } else {
            self.cur.push(span);
        }
    }

    /// The quote bars and list indent every line of the current block starts
    /// with, taking the pending list marker if there is one.
    fn prefix(&mut self) -> Vec<Span<'static>> {
        let mut spans = Vec::new();
        if self.quote_depth > 0 {
            spans.push(Span::styled("│ ".repeat(self.quote_depth), theme::muted()));
        }
        let outer: usize = self.indents.iter().rev().skip(1).sum();
        match self.marker.take() {
            Some(marker) => {
                spans.push(Span::raw(" ".repeat(outer)));
                spans.push(Span::styled(marker, theme::muted()));
            }
            None => {
                let all: usize = self.indents.iter().sum();
                if all > 0 {
                    spans.push(Span::raw(" ".repeat(all)));
                }
            }
        }
        spans
    }

    fn push_line(&mut self, spans: Vec<Span<'static>>) {
        if self.need_blank && !self.lines.is_empty() {
            self.lines.push(Line::raw(""));
        }
        self.need_blank = false;
        let mut line = self.prefix();
        line.extend(spans);
        self.lines.push(Line::from(line));
    }

    fn flush(&mut self) {
        if !self.cur.is_empty() {
            let spans = std::mem::take(&mut self.cur);
            self.push_line(spans);
        }
    }

    fn end_block(&mut self) {
        self.flush();
        self.need_blank = true;
    }

    fn event(&mut self, event: Event<'_>) {
        match event {
            Event::Start(tag) => self.start(tag),
            Event::End(tag) => self.end(tag),
            Event::Text(text) if self.in_code_block => {
                for line in text.trim_end_matches('\n').split('\n') {
                    let spans = vec![Span::raw("  "), Span::styled(line.to_string(), code())];
                    self.push_line(spans);
                }
            }
            Event::Text(text) => {
                let style = self.style();
                self.push_text(text.into_string(), style);
            }
            Event::Code(text) => {
                let style = self.style().patch(code());
                self.push_text(text.into_string(), style);
            }
            Event::InlineMath(text) | Event::DisplayMath(text) => {
                let style = self.style();
                self.push_text(text.into_string(), style);
            }
            Event::Html(text) | Event::InlineHtml(text) => {
                // Shown as written: in a transcript it is more often an
                // example than markup meant to disappear.
                let style = self.style();
                let mut parts = text.split('\n').peekable();
                while let Some(part) = parts.next() {
                    self.push_text(part.to_string(), style);
                    if parts.peek().is_some() && self.table.is_none() {
                        self.flush();
                    }
                }
            }
            Event::FootnoteReference(name) => {
                let style = self.style();
                self.push_text(format!("[^{name}]"), style);
            }
            // A newline in the source is kept: plain text that was never
            // meant as markdown keeps the line breaks it was written with.
            Event::SoftBreak | Event::HardBreak => {
                if self.table.is_some() {
                    self.push_text(" ".into(), Style::default());
                } else {
                    self.flush();
                }
            }
            Event::Rule => {
                self.flush();
                let rule = "─".repeat(self.width.min(40));
                self.push_line(vec![Span::styled(rule, theme::rule())]);
                self.need_blank = true;
            }
            Event::TaskListMarker(done) => {
                let mark = if done { "[x] " } else { "[ ] " };
                self.push_text(mark.into(), theme::muted());
            }
        }
    }

    fn start(&mut self, tag: Tag<'_>) {
        match tag {
            Tag::Paragraph => {}
            Tag::Heading { .. } => {
                self.flush();
                self.styles.push(theme::accent().add_modifier(Modifier::BOLD));
            }
            Tag::BlockQuote(_) => {
                self.flush();
                self.quote_depth += 1;
            }
            Tag::CodeBlock(kind) => {
                self.flush();
                self.in_code_block = true;
                if let CodeBlockKind::Fenced(lang) = kind
                    && !lang.is_empty()
                {
                    self.push_line(vec![Span::styled(lang.into_string(), theme::muted())]);
                }
            }
            Tag::List(start) => {
                self.flush();
                if self.lists.is_empty() && !self.lines.is_empty() {
                    self.need_blank = true;
                }
                self.lists.push(ListLevel { next: start });
            }
            Tag::Item => {
                self.flush();
                let marker = match self.lists.last_mut().and_then(|l| l.next.as_mut()) {
                    Some(n) => {
                        let m = format!("{n}. ");
                        *n += 1;
                        m
                    }
                    None => "• ".to_string(),
                };
                self.indents.push(marker.width());
                self.marker = Some(marker);
            }
            Tag::Table(alignments) => {
                self.flush();
                self.table = Some(Table {
                    alignments,
                    ..Table::default()
                });
            }
            Tag::TableHead => {
                if let Some(t) = self.table.as_mut() {
                    t.in_head = true;
                }
            }
            Tag::TableRow => {
                if let Some(t) = self.table.as_mut() {
                    t.rows.push(Vec::new());
                }
            }
            Tag::TableCell => self.cell.clear(),
            Tag::Emphasis => self.styles.push(Style::default().add_modifier(Modifier::ITALIC)),
            Tag::Strong => self.styles.push(Style::default().add_modifier(Modifier::BOLD)),
            Tag::Strikethrough => {
                self.styles
                    .push(Style::default().add_modifier(Modifier::CROSSED_OUT));
            }
            Tag::Link { dest_url, .. } => {
                self.styles.push(theme::link().add_modifier(Modifier::UNDERLINED));
                let at = if self.table.is_some() {
                    self.cell.len()
                } else {
                    self.cur.len()
                };
                self.link = Some((dest_url.into_string(), at));
            }
            Tag::Image { .. } => self.styles.push(theme::muted()),
            _ => {}
        }
    }

    fn end(&mut self, tag: TagEnd) {
        match tag {
            TagEnd::Paragraph | TagEnd::Heading(_) => {
                if matches!(tag, TagEnd::Heading(_)) {
                    self.styles.pop();
                }
                self.end_block();
            }
            TagEnd::BlockQuote(_) => {
                self.flush();
                self.quote_depth = self.quote_depth.saturating_sub(1);
                self.need_blank = true;
            }
            TagEnd::CodeBlock => {
                self.in_code_block = false;
                self.need_blank = true;
            }
            TagEnd::List(_) => {
                self.flush();
                self.lists.pop();
                if self.lists.is_empty() {
                    self.need_blank = true;
                }
            }
            TagEnd::Item => {
                self.flush();
                // An item with nothing in it still shows its marker.
                if self.marker.is_some() {
                    self.push_line(Vec::new());
                }
                self.indents.pop();
                // Items of a tight list sit on consecutive lines.
                self.need_blank = false;
            }
            TagEnd::Table => {
                if let Some(table) = self.table.take() {
                    self.emit_table(table);
                }
                self.need_blank = true;
            }
            TagEnd::TableHead => {
                if let Some(t) = self.table.as_mut() {
                    t.in_head = false;
                }
            }
            TagEnd::TableCell => {
                let cell = std::mem::take(&mut self.cell);
                if let Some(t) = self.table.as_mut() {
                    if t.in_head {
                        t.head.push(cell);
                    } else if let Some(row) = t.rows.last_mut() {
                        row.push(cell);
                    }
                }
            }
            TagEnd::Emphasis | TagEnd::Strong | TagEnd::Strikethrough | TagEnd::Image => {
                self.styles.pop();
            }
            TagEnd::Link => {
                self.styles.pop();
                if let Some((url, at)) = self.link.take() {
                    let spans = if self.table.is_some() {
                        &self.cell
                    } else {
                        &self.cur
                    };
                    let shown: String = spans[at.min(spans.len())..]
                        .iter()
                        .map(|s| s.content.as_ref())
                        .collect();
                    if !url.is_empty() && shown != url && self.table.is_none() {
                        self.push_text(format!(" ({url})"), theme::muted());
                    }
                }
            }
            _ => {}
        }
    }

    fn emit_table(&mut self, table: Table) {
        let columns = table
            .rows
            .iter()
            .map(Vec::len)
            .chain([table.head.len()])
            .max()
            .unwrap_or(0);
        if columns == 0 {
            return;
        }
        let cell_width = |c: &Vec<Span<'static>>| c.iter().map(|s| s.content.width()).sum::<usize>();
        let mut widths = vec![0usize; columns];
        for row in std::iter::once(&table.head).chain(&table.rows) {
            for (i, c) in row.iter().enumerate() {
                widths[i] = widths[i].max(cell_width(c));
            }
        }
        let indent: usize = self.quote_depth * 2 + self.indents.iter().sum::<usize>();
        let available = self.width.saturating_sub(indent);
        fit(&mut widths, available, SEPARATOR.width());

        let line_of = |cells: &[Vec<Span<'static>>], bold: bool| -> Vec<Span<'static>> {
            let mut spans = Vec::new();
            for (i, w) in widths.iter().enumerate() {
                if i > 0 {
                    spans.push(Span::styled(SEPARATOR, theme::rule()));
                }
                let mut cell = cells.get(i).cloned().unwrap_or_default();
                if bold {
                    for s in &mut cell {
                        s.style = s.style.add_modifier(Modifier::BOLD);
                    }
                }
                let align = table.alignments.get(i).copied().unwrap_or(Alignment::None);
                spans.extend(pad(truncate(cell, *w), *w, align));
            }
            spans
        };

        if !self.lines.is_empty() {
            self.need_blank = true;
        }
        if !table.head.is_empty() {
            let head = line_of(&table.head, true);
            self.push_line(head);
            let under = widths
                .iter()
                .map(|w| "─".repeat(*w))
                .collect::<Vec<_>>()
                .join("─┼─");
            self.push_line(vec![Span::styled(under, theme::rule())]);
        }
        for row in &table.rows {
            let line = line_of(row, false);
            self.push_line(line);
        }
    }
}

const SEPARATOR: &str = " │ ";

/// Shrink the widest columns until the row, separators included, fits in
/// `available`. A column keeps at least one cell, for its `…`.
fn fit(widths: &mut [usize], available: usize, sep: usize) {
    let total = |w: &[usize]| w.iter().sum::<usize>() + sep * w.len().saturating_sub(1);
    while total(widths) > available {
        let Some((i, &w)) = widths.iter().enumerate().max_by_key(|(_, w)| **w) else {
            return;
        };
        if w <= 1 {
            return;
        }
        widths[i] -= 1;
    }
}

/// `spans` cut to `width` columns, ending in `…` where something was cut.
fn truncate(spans: Vec<Span<'static>>, width: usize) -> Vec<Span<'static>> {
    let full: usize = spans.iter().map(|s| s.content.width()).sum();
    if full <= width {
        return spans;
    }
    let budget = width.saturating_sub(1);
    let mut used = 0;
    let mut out = Vec::new();
    let mut last_style = Style::default();
    'spans: for span in spans {
        last_style = span.style;
        let mut kept = String::new();
        for ch in span.content.chars() {
            let w = ch.width().unwrap_or(0);
            if used + w > budget {
                if !kept.is_empty() {
                    out.push(Span::styled(kept, span.style));
                }
                break 'spans;
            }
            used += w;
            kept.push(ch);
        }
        out.push(Span::styled(kept, span.style));
    }
    if width > 0 {
        out.push(Span::styled("…", last_style));
    }
    out
}

fn pad(mut spans: Vec<Span<'static>>, width: usize, align: Alignment) -> Vec<Span<'static>> {
    let used: usize = spans.iter().map(|s| s.content.width()).sum();
    let gap = width.saturating_sub(used);
    let (left, right) = match align {
        Alignment::Right => (gap, 0),
        Alignment::Center => (gap / 2, gap - gap / 2),
        Alignment::None | Alignment::Left => (0, gap),
    };
    if left > 0 {
        spans.insert(0, Span::raw(" ".repeat(left)));
    }
    if right > 0 {
        spans.push(Span::raw(" ".repeat(right)));
    }
    spans
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(lines: &[Line<'_>]) -> Vec<String> {
        lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect()
    }

    fn span<'a>(lines: &'a [Line<'_>], content: &str) -> &'a Span<'a> {
        lines
            .iter()
            .flat_map(|l| &l.spans)
            .find(|s| s.content == content)
            .unwrap_or_else(|| panic!("no span {content:?} in {:?}", text(lines)))
    }

    #[test]
    fn emphasis_is_styled_and_its_markers_are_gone() {
        let out = render("a **bold** and *slanted* `code` word", 80);
        assert_eq!(text(&out), ["a bold and slanted code word"]);
        assert!(span(&out, "bold").style.add_modifier.contains(Modifier::BOLD));
        assert!(
            span(&out, "slanted")
                .style
                .add_modifier
                .contains(Modifier::ITALIC)
        );
        assert_eq!(span(&out, "code").style.fg, Some(Color::Cyan));
    }

    #[test]
    fn line_breaks_in_plain_text_are_kept() {
        let out = render("first line\nsecond line", 80);
        assert_eq!(text(&out), ["first line", "second line"]);
    }

    #[test]
    fn headings_lose_their_hashes_and_blocks_are_spaced() {
        let out = render("# Title\n\nBody text.", 80);
        assert_eq!(text(&out), ["Title", "", "Body text."]);
        assert!(span(&out, "Title").style.add_modifier.contains(Modifier::BOLD));
    }

    #[test]
    fn lists_get_markers_and_nested_items_are_indented() {
        let out = render("Steps:\n\n1. one\n2. two\n   - inner\n- after", 80);
        assert_eq!(
            text(&out),
            ["Steps:", "", "1. one", "2. two", "   • inner", "", "• after"]
        );
    }

    #[test]
    fn code_blocks_are_indented_and_keep_their_lines() {
        let out = render("```rust\nfn main() {\n    x\n}\n```", 80);
        assert_eq!(text(&out), ["rust", "  fn main() {", "      x", "  }"]);
    }

    #[test]
    fn a_table_is_laid_out_in_columns() {
        let out = render("| Name | Count |\n|---|--:|\n| alpha | 1 |\n| b | 22 |", 80);
        assert_eq!(
            text(&out),
            ["Name  │ Count", "──────┼──────", "alpha │     1", "b     │    22",]
        );
        assert!(span(&out, "Name").style.add_modifier.contains(Modifier::BOLD));
    }

    #[test]
    fn a_wide_table_is_cut_to_fit() {
        let long = "x".repeat(50);
        let out = render(&format!("| a | b |\n|---|---|\n| short | {long} |"), 30);
        for line in text(&out) {
            assert!(line.width() <= 30, "{line:?} is wider than 30");
        }
        assert!(text(&out)[2].ends_with('…'), "{:?}", text(&out));
    }

    #[test]
    fn quotes_carry_a_bar() {
        let out = render("> quoted\n> more", 80);
        assert_eq!(text(&out), ["│ quoted", "│ more"]);
    }
}
