//! Markdown rendering for assistant messages with incremental streaming cache.
//!
//! Rendering walks `pulldown-cmark` events and emits styled, width-wrapped
//! terminal lines directly, without intermediate HTML. Untrusted text is
//! sanitized before layout so escape sequences cannot reach the terminal.

use pulldown_cmark::{CodeBlockKind, Event, Options, Parser, Tag, TagEnd};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use crate::highlight::highlight_code;
use crate::theme::Theme;
use crate::width::{display_width, sanitize_text, wrap_line};

const LIST_INDENT: usize = 2;
const CODE_PADDING: &str = "  ";
const QUOTE_MARKER: &str = "│ ";
const BULLET: &str = "• ";
const RULE_CHAR: &str = "─";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SpanKind {
    Normal,
    Html,
}

struct InlineBuf {
    lines: Vec<Vec<Span<'static>>>,
}

impl InlineBuf {
    fn new() -> Self {
        Self {
            lines: vec![Vec::new()],
        }
    }

    fn push_span(&mut self, span: Span<'static>) {
        if span.content.is_empty() {
            return;
        }
        self.lines
            .last_mut()
            .expect("inline buffer has a line")
            .push(span);
    }

    fn hard_break(&mut self) {
        self.lines.push(Vec::new());
    }

    fn line_width(&self) -> usize {
        self.lines.last().map_or(0, |line| spans_width(line))
    }
}

fn spans_width(spans: &[Span<'_>]) -> usize {
    spans
        .iter()
        .map(|span| display_width(span.content.as_ref()))
        .sum()
}

struct InlineStyles {
    bold: usize,
    italic: usize,
    strike: usize,
    link_depth: usize,
    links: Vec<LinkFrame>,
    images: Vec<usize>,
}

struct LinkFrame {
    url: String,
    start: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ItemState {
    indent_width: usize,
    bullet_width: usize,
    task: Option<bool>,
    content_started: bool,
}

impl ItemState {
    fn prefix_width(&self) -> usize {
        self.indent_width
            + self.bullet_width
            + match self.task {
                Some(true) => 4,
                Some(false) => 4,
                None => 0,
            }
    }
}

struct ListState {
    ordered: bool,
    next: u64,
    indent: usize,
    bullet: String,
    item: Option<ItemState>,
}

struct CodeBuf {
    language: Option<String>,
    text: String,
}

struct TableRow {
    header: bool,
    cells: Vec<Vec<Span<'static>>>,
}

struct TableState {
    rows: Vec<TableRow>,
    current_row: Vec<Vec<Span<'static>>>,
    in_head: bool,
    columns: usize,
}

struct Renderer<'a> {
    width: usize,
    theme: &'a Theme,
    out: Vec<Line<'static>>,
    inline: Option<InlineBuf>,
    styles: InlineStyles,
    quote_depth: usize,
    lists: Vec<ListState>,
    heading: bool,
    code: Option<CodeBuf>,
    table: Option<TableState>,
    table_header: bool,
}

impl<'a> Renderer<'a> {
    fn new(width: usize, theme: &'a Theme) -> Self {
        Self {
            width,
            theme,
            out: Vec::new(),
            inline: None,
            styles: InlineStyles {
                bold: 0,
                italic: 0,
                strike: 0,
                link_depth: 0,
                links: Vec::new(),
                images: Vec::new(),
            },
            quote_depth: 0,
            lists: Vec::new(),
            heading: false,
            code: None,
            table: None,
            table_header: false,
        }
    }

    fn ensure_inline(&mut self) {
        if self.inline.is_none() {
            self.inline = Some(InlineBuf::new());
        }
    }

    fn base_style(&self) -> Style {
        if self.heading || self.table_header {
            self.theme.accent
        } else if self.quote_depth > 0 {
            self.theme.dim
        } else {
            self.theme.base
        }
    }

    fn span_style(&self, kind: SpanKind) -> Style {
        let mut style = match kind {
            SpanKind::Html => self.theme.dim,
            SpanKind::Normal if self.styles.link_depth > 0 => self.theme.link,
            SpanKind::Normal => self.base_style(),
        };
        if self.styles.bold > 0 {
            style = style.add_modifier(Modifier::BOLD);
        }
        if self.styles.italic > 0 {
            style = style.add_modifier(Modifier::ITALIC);
        }
        if self.styles.strike > 0 {
            style = style.add_modifier(Modifier::CROSSED_OUT);
        }
        style
    }

    fn push_text(&mut self, text: &str, kind: SpanKind) {
        self.ensure_inline();
        let cleaned = sanitize_text(text);
        let style = self.span_style(kind);
        let buf = self.inline.as_mut().expect("inline buffer started");
        let mut first = true;
        for part in cleaned.split('\n') {
            if !first {
                buf.hard_break();
            }
            first = false;
            if !part.is_empty() {
                buf.push_span(Span::styled(part.to_string(), style));
            }
        }
    }

    fn maybe_sep(&mut self) {
        if self.quote_depth > 0 || !self.lists.is_empty() || self.table.is_some() {
            return;
        }
        let last_blank = self
            .out
            .last()
            .is_none_or(|line| spans_width(&line.spans) == 0);
        if !self.out.is_empty() && !last_blank {
            self.out.push(Line::default());
        }
    }

    fn prefix_parts(&mut self) -> (String, String) {
        let quote = QUOTE_MARKER.repeat(self.quote_depth);
        let Some(list) = self.lists.last_mut() else {
            return (quote.clone(), quote);
        };
        let Some(item) = list.item.as_mut() else {
            return (quote.clone(), quote);
        };
        let width = item.prefix_width();
        let spaces = " ".repeat(width);
        let first_item = if item.content_started {
            spaces.clone()
        } else {
            item.content_started = true;
            let task = match item.task {
                Some(true) => "[x] ",
                Some(false) => "[ ] ",
                None => "",
            };
            format!("{}{}{}", " ".repeat(item.indent_width), list.bullet, task)
        };
        (format!("{quote}{first_item}"), format!("{quote}{spaces}"))
    }

    fn emit_pending_item_prefix(&mut self) {
        let has_pending = self
            .lists
            .last()
            .and_then(|list| list.item)
            .is_some_and(|item| !item.content_started);
        if !has_pending {
            return;
        }
        let (first, _) = self.prefix_parts();
        let line = Line::from(Span::styled(first, self.theme.dim)).style(self.theme.dim);
        let rows = wrap_line(line, self.width);
        self.out.extend(rows);
    }

    fn flush_inline(&mut self) {
        let Some(mut buf) = self.inline.take() else {
            return;
        };
        while buf.lines.len() > 1 && buf.lines.last().is_some_and(|line| line.is_empty()) {
            buf.lines.pop();
        }
        let (first, cont) = self.prefix_parts();
        let prefix_style = self.theme.dim;
        for (index, spans) in buf.lines.into_iter().enumerate() {
            let fp = if index == 0 {
                first.as_str()
            } else {
                cont.as_str()
            };
            let rows = emit_prefixed(spans, fp, &cont, prefix_style, self.width);
            self.out.extend(rows);
        }
    }

    fn start_link(&mut self, url: &str) {
        self.ensure_inline();
        let start = self
            .inline
            .as_ref()
            .and_then(|buf| buf.lines.last())
            .map_or(0, Vec::len);
        let url = sanitize_text(url).replace('\n', " ");
        self.styles.links.push(LinkFrame { url, start });
        self.styles.link_depth += 1;
    }

    fn end_link(&mut self) {
        self.styles.link_depth = self.styles.link_depth.saturating_sub(1);
        let Some(frame) = self.styles.links.pop() else {
            return;
        };
        if frame.url.is_empty() {
            return;
        }
        let Some(buf) = self.inline.as_mut() else {
            return;
        };
        let line = buf.lines.last().cloned().unwrap_or_default();
        let link_text: String = line
            .iter()
            .skip(frame.start.min(line.len()))
            .map(|span| span.content.as_ref())
            .collect();
        if link_text == frame.url {
            return;
        }
        let used = buf.line_width();
        let suffix = if link_text.is_empty() {
            format!("({})", frame.url)
        } else {
            format!(" ({})", frame.url)
        };
        if used + display_width(&suffix) <= self.width.max(1) {
            let style = self.theme.dim;
            buf.push_span(Span::styled(suffix, style));
        }
    }

    fn start_image(&mut self) {
        self.ensure_inline();
        let start = self
            .inline
            .as_ref()
            .and_then(|buf| buf.lines.last())
            .map_or(0, Vec::len);
        self.styles.images.push(start);
    }

    fn end_image(&mut self) {
        let Some(start) = self.styles.images.pop() else {
            return;
        };
        let Some(buf) = self.inline.as_mut() else {
            return;
        };
        let Some(line) = buf.lines.last_mut() else {
            return;
        };
        let start = start.min(line.len());
        let alt: String = line
            .drain(start..)
            .map(|span| span.content.into_owned())
            .collect();
        let label = if alt.is_empty() {
            "[image]".to_string()
        } else {
            format!("[image: {alt}]")
        };
        let mut style = self.theme.dim;
        if self.styles.bold > 0 {
            style = style.add_modifier(Modifier::BOLD);
        }
        if self.styles.italic > 0 {
            style = style.add_modifier(Modifier::ITALIC);
        }
        buf.push_span(Span::styled(label, style));
    }

    fn push_code(&mut self, code: &str) {
        let cleaned = sanitize_text(code);
        let mut style = self.theme.code_inline;
        if self.styles.bold > 0 {
            style = style.add_modifier(Modifier::BOLD);
        }
        if self.styles.italic > 0 {
            style = style.add_modifier(Modifier::ITALIC);
        }
        if self.styles.strike > 0 {
            style = style.add_modifier(Modifier::CROSSED_OUT);
        }
        self.ensure_inline();
        let buf = self.inline.as_mut().expect("inline buffer started");
        let mut first = true;
        for part in cleaned.split('\n') {
            if !first {
                buf.hard_break();
            }
            first = false;
            buf.push_span(Span::styled(part.to_string(), style));
        }
    }

    fn emit_code_block(&mut self, code: &CodeBuf) {
        self.maybe_sep();
        let raw = code.text.strip_suffix('\n').unwrap_or(&code.text);
        let highlight_lines = highlight_code(raw, code.language.as_deref(), self.theme);
        let quote = QUOTE_MARKER.repeat(self.quote_depth);
        for line in highlight_lines {
            self.emit_code_line(line, &quote);
        }
    }

    fn emit_code_line(&mut self, line: Line<'static>, quote: &str) {
        let width = self.width.max(1);
        let quote_width = display_width(quote);
        let prefix_width = quote_width + CODE_PADDING.len();
        let mut spans = Vec::new();
        if !quote.is_empty() {
            spans.push(Span::styled(quote.to_string(), self.theme.dim));
        }
        spans.push(Span::styled(
            CODE_PADDING.to_string(),
            self.theme.code_block,
        ));

        if prefix_width >= width {
            let mut all = spans;
            all.extend(line.spans);
            let wrapped = wrap_line(Line::from(all).style(self.theme.code_block), width);
            self.out.extend(wrapped);
            return;
        }
        let mut content = line;
        content.style = self.theme.code_block;
        let rows = wrap_line(content, width - prefix_width);
        for row in rows {
            let mut row_spans = spans.clone();
            row_spans.extend(row.spans);
            let mut new_line = Line::from(row_spans);
            new_line.style = self.theme.code_block;
            new_line.alignment = row.alignment;
            self.out.push(new_line);
        }
    }

    fn emit_table(&mut self, table: &TableState) {
        if table.rows.is_empty() {
            return;
        }
        self.maybe_sep();
        let cols = table
            .rows
            .iter()
            .map(|row| row.cells.len())
            .max()
            .unwrap_or(0)
            .max(table.columns);
        if cols == 0 {
            return;
        }
        let mut col_widths = vec![0usize; cols];
        for row in &table.rows {
            for (index, cell) in row.cells.iter().enumerate() {
                let width = spans_width(cell);
                if width > col_widths[index] {
                    col_widths[index] = width;
                }
            }
        }
        let gap = 2usize;
        let total: usize = col_widths.iter().sum::<usize>() + gap * cols.saturating_sub(1);
        let width = self.width.max(1);
        if total <= width {
            for (row_index, row) in table.rows.iter().enumerate() {
                let mut spans = Vec::new();
                for (col, col_width) in col_widths.iter().enumerate() {
                    if col > 0 {
                        spans.push(Span::raw(" ".repeat(gap)));
                    }
                    let cell = row.cells.get(col);
                    let cell_width = cell.map_or(0, |cell| spans_width(cell));
                    if let Some(cell) = cell {
                        spans.extend(cell.iter().cloned());
                    }
                    let pad = col_width.saturating_sub(cell_width);
                    if pad > 0 {
                        spans.push(Span::raw(" ".repeat(pad)));
                    }
                }
                self.out.push(Line::from(spans));
                let last_header = row.header
                    && table
                        .rows
                        .get(row_index + 1)
                        .is_none_or(|next| !next.header);
                if last_header {
                    let mut sep = Vec::new();
                    for (col, col_width) in col_widths.iter().enumerate() {
                        if col > 0 {
                            sep.push(Span::styled(" ".repeat(gap), self.theme.dim));
                        }
                        sep.push(Span::styled(RULE_CHAR.repeat(*col_width), self.theme.dim));
                    }
                    self.out.push(Line::from(sep));
                }
            }
        } else {
            for (row_index, row) in table.rows.iter().enumerate() {
                let mut spans = Vec::new();
                for col in 0..cols {
                    if col > 0 {
                        spans.push(Span::styled(" | ".to_string(), self.theme.dim));
                    }
                    if let Some(cell) = row.cells.get(col) {
                        spans.extend(cell.iter().cloned());
                    }
                }
                self.out.extend(wrap_line(Line::from(spans), width));
                let last_header = row.header
                    && table
                        .rows
                        .get(row_index + 1)
                        .is_none_or(|next| !next.header);
                if last_header {
                    let sep = Line::from(Span::styled(RULE_CHAR.repeat(width), self.theme.dim))
                        .style(self.theme.dim);
                    self.out.push(sep);
                }
            }
        }
    }

    fn end_cell(&mut self) {
        let Some(buf) = self.inline.take() else {
            return;
        };
        let mut spans = Vec::new();
        for (index, line) in buf.lines.into_iter().enumerate() {
            if index > 0 {
                spans.push(Span::raw(" "));
            }
            spans.extend(line);
        }
        if let Some(table) = self.table.as_mut() {
            table.current_row.push(spans);
        }
    }

    fn handle_start(&mut self, tag: Tag<'_>) {
        match tag {
            Tag::Paragraph => {
                self.maybe_sep();
                self.ensure_inline();
            }
            Tag::Heading { .. } => {
                self.flush_inline();
                self.maybe_sep();
                self.heading = true;
                self.ensure_inline();
            }
            Tag::BlockQuote(_) => {
                self.flush_inline();
                if self.quote_depth == 0 {
                    self.maybe_sep();
                }
                self.quote_depth += 1;
            }
            Tag::CodeBlock(kind) => {
                self.flush_inline();
                self.emit_pending_item_prefix();
                let language = match kind {
                    CodeBlockKind::Fenced(info) => info
                        .split(|ch: char| ch.is_whitespace() || ch == ',')
                        .next()
                        .filter(|token| !token.is_empty())
                        .map(str::to_string),
                    CodeBlockKind::Indented => None,
                };
                self.code = Some(CodeBuf {
                    language,
                    text: String::new(),
                });
            }
            Tag::HtmlBlock => {
                self.flush_inline();
                self.maybe_sep();
                self.ensure_inline();
            }
            Tag::List(start) => {
                self.flush_inline();
                if self.lists.is_empty() {
                    self.maybe_sep();
                } else {
                    self.emit_pending_item_prefix();
                }
                let indent = self
                    .lists
                    .last()
                    .map_or(0, |list| list.indent + LIST_INDENT);
                let ordered = start.is_some();
                self.lists.push(ListState {
                    ordered,
                    next: start.unwrap_or(1),
                    indent,
                    bullet: String::new(),
                    item: None,
                });
            }
            Tag::Item => {
                self.flush_inline();
                if let Some(list) = self.lists.last_mut() {
                    let bullet = if list.ordered {
                        let number = list.next;
                        list.next += 1;
                        format!("{number}. ")
                    } else {
                        BULLET.to_string()
                    };
                    list.bullet = bullet.clone();
                    list.item = Some(ItemState {
                        indent_width: list.indent,
                        bullet_width: display_width(&bullet),
                        task: None,
                        content_started: false,
                    });
                }
            }
            Tag::Table(alignments) => {
                self.flush_inline();
                self.table = Some(TableState {
                    rows: Vec::new(),
                    current_row: Vec::new(),
                    in_head: false,
                    columns: alignments.len(),
                });
            }
            Tag::TableHead => {
                if let Some(table) = self.table.as_mut() {
                    table.in_head = true;
                    table.current_row = Vec::new();
                }
                self.table_header = true;
            }
            Tag::TableRow => {
                if let Some(table) = self.table.as_mut() {
                    table.current_row = Vec::new();
                }
            }
            Tag::TableCell => {
                self.inline = Some(InlineBuf::new());
            }
            Tag::Emphasis => {
                self.ensure_inline();
                self.styles.italic += 1;
            }
            Tag::Strong => {
                self.ensure_inline();
                self.styles.bold += 1;
            }
            Tag::Strikethrough => {
                self.ensure_inline();
                self.styles.strike += 1;
            }
            Tag::Link { dest_url, .. } => self.start_link(&dest_url),
            Tag::Image { .. } => self.start_image(),
            _ => {
                self.ensure_inline();
            }
        }
    }

    fn handle_end(&mut self, end: TagEnd) {
        match end {
            TagEnd::Paragraph => self.flush_inline(),
            TagEnd::Heading(_) => {
                self.flush_inline();
                self.heading = false;
            }
            TagEnd::BlockQuote(_) => {
                self.flush_inline();
                self.quote_depth = self.quote_depth.saturating_sub(1);
            }
            TagEnd::CodeBlock => {
                if let Some(code) = self.code.take() {
                    self.emit_code_block(&code);
                }
            }
            TagEnd::HtmlBlock => self.flush_inline(),
            TagEnd::List(_) => {
                self.flush_inline();
                self.lists.pop();
            }
            TagEnd::Item => {
                self.flush_inline();
                self.emit_pending_item_prefix();
                if let Some(list) = self.lists.last_mut() {
                    list.item = None;
                }
            }
            TagEnd::Table => {
                if let Some(table) = self.table.take() {
                    self.emit_table(&table);
                }
                self.table_header = false;
            }
            TagEnd::TableHead => {
                if let Some(table) = self.table.as_mut() {
                    if !table.current_row.is_empty() {
                        let cells = std::mem::take(&mut table.current_row);
                        table.rows.push(TableRow {
                            header: true,
                            cells,
                        });
                    }
                    table.in_head = false;
                }
                self.table_header = false;
            }
            TagEnd::TableRow => {
                if let Some(table) = self.table.as_mut()
                    && !table.current_row.is_empty()
                {
                    let cells = std::mem::take(&mut table.current_row);
                    let header = table.in_head;
                    table.rows.push(TableRow { header, cells });
                }
            }
            TagEnd::TableCell => self.end_cell(),
            TagEnd::Emphasis => self.styles.italic = self.styles.italic.saturating_sub(1),
            TagEnd::Strong => self.styles.bold = self.styles.bold.saturating_sub(1),
            TagEnd::Strikethrough => self.styles.strike = self.styles.strike.saturating_sub(1),
            TagEnd::Link => self.end_link(),
            TagEnd::Image => self.end_image(),
            _ => {}
        }
    }

    fn finish(mut self) -> Vec<Line<'static>> {
        self.flush_inline();
        self.out
    }
}

fn emit_prefixed(
    spans: Vec<Span<'static>>,
    first_prefix: &str,
    cont_prefix: &str,
    prefix_style: Style,
    width: usize,
) -> Vec<Line<'static>> {
    let width = width.max(1);
    let prefix_width = display_width(first_prefix).max(display_width(cont_prefix));
    if first_prefix.is_empty() && cont_prefix.is_empty() {
        return wrap_line(Line::from(spans), width);
    }
    if prefix_width >= width {
        let mut all = Vec::new();
        if !first_prefix.is_empty() {
            all.push(Span::styled(first_prefix.to_string(), prefix_style));
        }
        all.extend(spans);
        return wrap_line(Line::from(all), width);
    }
    let rows = wrap_line(Line::from(spans), width - prefix_width);
    rows.into_iter()
        .enumerate()
        .map(|(index, row)| {
            let prefix = if index == 0 {
                first_prefix
            } else {
                cont_prefix
            };
            let mut new_spans = Vec::new();
            if !prefix.is_empty() {
                new_spans.push(Span::styled(prefix.to_string(), prefix_style));
            }
            new_spans.extend(row.spans);
            let mut line = Line::from(new_spans);
            line.style = row.style;
            line.alignment = row.alignment;
            line
        })
        .collect()
}

/// Render Markdown to styled terminal lines fitting `width` cells.
///
/// Empty or whitespace-only input returns an empty vector. Top-level blocks
/// are separated by one blank line. Rendering never panics on malformed or
/// unclosed Markdown and sanitizes all text before layout.
pub fn render_markdown(markdown: &str, width: usize, theme: &Theme) -> Vec<Line<'static>> {
    if markdown.trim().is_empty() {
        return Vec::new();
    }
    // Sanitize once so escape sequences that the parser splits across text
    // events (for example around `[`) are still removed as a whole.
    let cleaned = sanitize_text(markdown);
    if cleaned.trim().is_empty() {
        return Vec::new();
    }
    let mut renderer = Renderer::new(width, theme);
    let options =
        Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
    for event in Parser::new_ext(&cleaned, options) {
        match event {
            Event::Start(tag) => renderer.handle_start(tag),
            Event::End(end) => renderer.handle_end(end),
            Event::Text(text) => {
                if let Some(code) = renderer.code.as_mut() {
                    code.text.push_str(&text);
                } else {
                    renderer.push_text(&text, SpanKind::Normal);
                }
            }
            Event::Code(code) => renderer.push_code(&code),
            Event::InlineMath(text) | Event::DisplayMath(text) => {
                renderer.push_code(&text);
            }
            Event::Html(html) | Event::InlineHtml(html) => {
                renderer.push_text(&html, SpanKind::Html);
            }
            Event::SoftBreak => renderer.push_text(" ", SpanKind::Normal),
            Event::HardBreak => {
                renderer.ensure_inline();
                if let Some(buf) = renderer.inline.as_mut() {
                    buf.hard_break();
                }
            }
            Event::Rule => {
                renderer.flush_inline();
                renderer.maybe_sep();
                let width = width.max(1);
                let line =
                    Line::from(Span::styled(RULE_CHAR.repeat(width), theme.dim)).style(theme.dim);
                renderer.out.push(line);
            }
            Event::TaskListMarker(checked) => {
                if let Some(item) = renderer
                    .lists
                    .last_mut()
                    .and_then(|list| list.item.as_mut())
                {
                    item.task = Some(checked);
                }
            }
            Event::FootnoteReference(label) => {
                renderer.push_text(&format!("[^{label}]"), SpanKind::Html);
            }
        }
    }
    renderer.finish()
}

fn is_list_marker(content: &str) -> bool {
    let bytes = content.as_bytes();
    if bytes.len() >= 2 && matches!(bytes[0], b'-' | b'*' | b'+') && bytes[1].is_ascii_whitespace()
    {
        return true;
    }
    let mut index = 0usize;
    while index < bytes.len() && bytes[index].is_ascii_digit() && index < 9 {
        index += 1;
    }
    index > 0
        && index + 1 < bytes.len()
        && matches!(bytes[index], b'.' | b')')
        && bytes[index + 1].is_ascii_whitespace()
}

fn looks_like_link_def(line: &str) -> bool {
    let trimmed = line.trim_start_matches([' ', '\t']);
    trimmed.starts_with('[') && trimmed.contains("]:")
}

fn fence_marker(trimmed: &str) -> Option<(char, usize)> {
    let first = trimmed.chars().next()?;
    if first != '`' && first != '~' {
        return None;
    }
    let run = trimmed.chars().take_while(|ch| *ch == first).count();
    if run < 3 {
        return None;
    }
    if first == '`' && trimmed[run..].contains('`') {
        return None;
    }
    Some((first, run))
}

fn closes_fence(trimmed: &str, ch: char, len: usize) -> bool {
    let run = trimmed
        .chars()
        .take_while(|candidate| *candidate == ch)
        .count();
    run >= len && trimmed[run..].trim().is_empty()
}

fn commit_boundary(markdown: &str) -> usize {
    let mut fence: Option<(char, usize)> = None;
    let mut pending_blank_end: Option<usize> = None;
    let mut candidate = 0usize;
    let mut offset = 0usize;
    for raw in markdown.split_inclusive('\n') {
        let line = raw.strip_suffix('\n').unwrap_or(raw);
        let line = line.strip_suffix('\r').unwrap_or(line);
        let trimmed = line.trim_start_matches([' ', '\t']);
        if let Some((ch, len)) = fence {
            if closes_fence(trimmed, ch, len) {
                fence = None;
            }
            pending_blank_end = None;
            offset += raw.len();
            continue;
        }
        if let Some((ch, len)) = fence_marker(trimmed) {
            fence = Some((ch, len));
            pending_blank_end = None;
            offset += raw.len();
            continue;
        }
        if line.trim().is_empty() {
            pending_blank_end = Some(offset + raw.len());
            offset += raw.len();
            continue;
        }
        if looks_like_link_def(line) {
            return 0;
        }
        if let Some(blank_end) = pending_blank_end.take() {
            let indent: usize = line
                .chars()
                .take_while(|ch| *ch == ' ' || *ch == '\t')
                .map(|ch| if ch == '\t' { 4 } else { 1 })
                .sum();
            let continues_block =
                indent >= 2 || is_list_marker(trimmed) || trimmed.starts_with('>');
            if !continues_block {
                candidate = candidate.max(blank_end);
            }
        }
        offset += raw.len();
    }
    candidate
}

/// Incremental Markdown renderer for streaming assistant output.
///
/// Complete top-level blocks ending at a blank line outside a fenced code
/// block are cached per width and theme. Appends reuse committed lines and
/// re-parse only the unstable tail; shrinking, source changes, width changes,
/// and theme changes reset the cache. Output always equals
/// [`render_markdown`] on the full text.
#[derive(Debug)]
pub struct MarkdownCache {
    width: usize,
    theme: Option<Theme>,
    source: String,
    committed_len: usize,
    committed_lines: Vec<Line<'static>>,
    rendered: Vec<Line<'static>>,
}

impl MarkdownCache {
    /// Create an empty cache.
    pub fn new() -> Self {
        Self {
            width: 0,
            theme: None,
            source: String::new(),
            committed_len: 0,
            committed_lines: Vec::new(),
            rendered: Vec::new(),
        }
    }

    fn reset(&mut self, width: usize, theme: &Theme) {
        self.width = width;
        self.theme = Some(*theme);
        self.source.clear();
        self.committed_len = 0;
        self.committed_lines.clear();
        self.rendered.clear();
    }

    /// Render `markdown`, reusing committed blocks from previous calls.
    pub fn render(&mut self, markdown: &str, width: usize, theme: &Theme) -> Vec<Line<'static>> {
        let compatible = self.theme.as_ref() == Some(theme)
            && self.width == width
            && markdown.starts_with(&self.source);
        if !compatible {
            self.reset(width, theme);
        } else if markdown == self.source {
            return self.rendered.clone();
        }

        let boundary = commit_boundary(markdown);
        if boundary < self.committed_len {
            self.committed_len = 0;
            self.committed_lines.clear();
        }
        if boundary > self.committed_len {
            let segment = &markdown[self.committed_len..boundary];
            let segment_lines = render_markdown(segment, width, theme);
            if !segment_lines.is_empty() {
                if !self.committed_lines.is_empty() {
                    self.committed_lines.push(Line::default());
                }
                self.committed_lines.extend(segment_lines);
            }
            self.committed_len = boundary;
        }
        let tail = if self.committed_len <= markdown.len() {
            &markdown[self.committed_len..]
        } else {
            markdown
        };
        let tail_lines = render_markdown(tail, width, theme);
        let mut result = self.committed_lines.clone();
        if !tail_lines.is_empty() {
            if !result.is_empty() {
                result.push(Line::default());
            }
            result.extend(tail_lines);
        }

        self.source.clear();
        self.source.push_str(markdown);
        self.rendered = result.clone();
        result
    }
}

impl Default for MarkdownCache {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn list_marker_detection() {
        assert!(is_list_marker("- item"));
        assert!(is_list_marker("* item"));
        assert!(is_list_marker("+ item"));
        assert!(is_list_marker("12. item"));
        assert!(is_list_marker("3) item"));
        assert!(!is_list_marker("-item"));
        assert!(!is_list_marker("---"));
        assert!(!is_list_marker("text"));
    }

    #[test]
    fn commit_boundary_skips_fences_and_continuing_blocks() {
        assert_eq!(commit_boundary("one\n\ntwo"), 5);
        assert_eq!(commit_boundary("one\n\n```\ncode\n\nmore\n```\n\n"), 0);
        assert_eq!(commit_boundary("one\n\n```\ncode\n```\n\ntwo"), 19);
        assert_eq!(commit_boundary("- a\n\n- b"), 0);
    }

    #[test]
    fn empty_input_renders_no_lines() {
        let theme = Theme::dark();
        assert!(render_markdown("", 40, &theme).is_empty());
        assert!(render_markdown("   \n\n", 40, &theme).is_empty());
    }
}
