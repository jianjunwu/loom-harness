//! Renderer for declarative extension custom UI documents.

use loom_app_client::{UiDocument, UiListItem, UiNode};
use ratatui::style::Style;
use ratatui::text::{Line, Span};

use crate::app::ExtensionUiControlState;
use crate::editor::Composer;
use crate::theme::Theme;
use crate::width::{display_width, sanitize_text, truncate_with_ellipsis, wrap_text};

use super::format::{sanitize_inline, spans_width, truncate_spans};
use super::modal::{CursorSpec, ModalView};

const MAX_EXTENSION_UI_LINES: usize = 512;
const HINTS_CONTROLS: &str =
    "Tab/Shift+Tab focus · ↑/↓ adjust · ←/→ cycle/toggle · Enter submit · Esc cancel";
const HINTS_PLAIN: &str = "↑/↓ PgUp/PgDn scroll · Enter submit · Esc cancel";

struct RenderContext<'a> {
    controls: &'a [ExtensionUiControlState],
    focused_id: Option<&'a str>,
    theme: &'a Theme,
}

struct Block {
    lines: Vec<Line<'static>>,
    cursor: Option<CursorSpec>,
}

fn line_width(line: &Line<'_>) -> usize {
    line.spans
        .iter()
        .map(|span| display_width(span.content.as_ref()))
        .sum()
}

fn fit_line(mut line: Line<'static>, width: usize) -> Line<'static> {
    line.spans = truncate_spans(&line.spans, width.max(1));
    line
}

fn selectable_line(text: String, focused: bool, width: usize, theme: &Theme) -> Line<'static> {
    let width = width.max(1);
    if focused {
        let truncated = truncate_with_ellipsis(&text, width);
        Line::from(Span::styled(truncated, theme.selection))
    } else {
        fit_line(Line::from(Span::styled(text, theme.base)), width)
    }
}

fn wrapped_styled(text: &str, width: usize, style: Style) -> Vec<Line<'static>> {
    wrap_text(&sanitize_text(text), width.max(1))
        .into_iter()
        .map(|row| Line::from(Span::styled(row, style)))
        .collect()
}

fn render_text(text: &str, link: Option<&str>, ctx: &RenderContext<'_>, width: usize) -> Block {
    let mut lines = Vec::new();
    if !text.is_empty() {
        lines.extend(wrapped_styled(text, width, ctx.theme.base));
    }
    if let Some(link) = link {
        let link = sanitize_inline(link);
        let link = link.trim();
        if !link.is_empty() {
            lines.extend(wrapped_styled(link, width, ctx.theme.link));
        }
    }
    Block {
        lines,
        cursor: None,
    }
}

fn render_list(items: &[UiListItem], ctx: &RenderContext<'_>, width: usize) -> Block {
    let mut lines = Vec::new();
    for item in items {
        let label = sanitize_inline(&item.label);
        let mut row = format!("• {label}");
        if let Some(detail) = item.detail.as_deref() {
            let detail = sanitize_inline(detail);
            if !detail.trim().is_empty() {
                row.push_str(" — ");
                row.push_str(&detail);
            }
        }
        lines.extend(wrapped_styled(&row, width, ctx.theme.base));
        if let Some(link) = item.link.as_deref() {
            let link = sanitize_inline(link);
            let link = link.trim();
            if !link.is_empty() {
                lines.extend(wrapped_styled(&format!("  {link}"), width, ctx.theme.link));
            }
        }
    }
    Block {
        lines,
        cursor: None,
    }
}

fn render_progress(
    label: Option<&str>,
    current: u64,
    total: Option<u64>,
    ctx: &RenderContext<'_>,
    width: usize,
) -> Block {
    let width = width.max(1);
    let mut spans = Vec::new();
    let label = label.map(sanitize_inline).unwrap_or_default();
    if !label.trim().is_empty() {
        spans.push(Span::styled(label, ctx.theme.base));
        spans.push(Span::raw(" "));
    }
    match total {
        Some(total) if total > 0 => {
            let current = current.min(total);
            let suffix = format!(" {current}/{total}");
            let suffix_width = display_width(&suffix);
            let available = width
                .saturating_sub(spans_width(&spans).saturating_add(suffix_width))
                .clamp(1, 40);
            let filled =
                ((current as u128).saturating_mul(available as u128) / total as u128) as usize;
            let filled = filled.min(available);
            let bar = format!("[{}{}]", "█".repeat(filled), "░".repeat(available - filled));
            spans.push(Span::styled(bar, ctx.theme.accent));
            spans.push(Span::styled(suffix, ctx.theme.dim));
        }
        _ => {
            spans.push(Span::styled(current.to_string(), ctx.theme.dim));
        }
    }
    Block {
        lines: vec![fit_line(Line::from(spans), width)],
        cursor: None,
    }
}

fn render_select(
    id: &str,
    label: &str,
    options: &[String],
    ctx: &RenderContext<'_>,
    width: usize,
) -> Block {
    let focused = ctx.focused_id == Some(id);
    let selected = match ctx.controls.iter().find(|control| control.id() == id) {
        Some(ExtensionUiControlState::Select {
            options: state_options,
            selected,
            ..
        }) => state_options
            .get(*selected)
            .or_else(|| options.get(*selected))
            .cloned()
            .unwrap_or_default(),
        _ => options.first().cloned().unwrap_or_default(),
    };
    let marker = if focused { "› " } else { "  " };
    let text = format!(
        "{marker}{}: ‹{}›",
        sanitize_inline(label),
        sanitize_inline(&selected)
    );
    Block {
        lines: vec![selectable_line(text, focused, width, ctx.theme)],
        cursor: None,
    }
}

fn render_confirm(
    id: &str,
    label: &str,
    default: Option<bool>,
    ctx: &RenderContext<'_>,
    width: usize,
) -> Block {
    let focused = ctx.focused_id == Some(id);
    let value = match ctx.controls.iter().find(|control| control.id() == id) {
        Some(ExtensionUiControlState::Confirm { value, .. }) => *value,
        _ => default.unwrap_or(false),
    };
    let marker = if focused { "› " } else { "  " };
    let text = format!(
        "{marker}{}: [{}]",
        sanitize_inline(label),
        if value { "x" } else { " " }
    );
    Block {
        lines: vec![selectable_line(text, focused, width, ctx.theme)],
        cursor: None,
    }
}

fn masked_lines(
    composer: &Composer,
    width: usize,
    theme: &Theme,
) -> (Vec<Line<'static>>, usize, usize) {
    let width = width.max(1);
    let layout = composer.layout(width);
    let mut lines = Vec::with_capacity(layout.rows.len());
    for row in &layout.rows {
        let mut text = String::new();
        for cell in &row.cells {
            if cell.text == "\n" {
                continue;
            }
            for _ in 0..cell.width.max(1) {
                text.push('•');
            }
        }
        lines.push(Line::from(Span::styled(
            truncate_with_ellipsis(&text, width),
            theme.base,
        )));
    }
    if lines.is_empty() {
        lines.push(Line::from(Span::styled(String::new(), theme.base)));
    }
    let (row, col) = composer.cursor_position(width);
    (lines, row, col)
}

fn render_input(
    id: &str,
    label: &str,
    placeholder: Option<&str>,
    default: Option<&str>,
    secret: bool,
    ctx: &RenderContext<'_>,
    width: usize,
) -> Block {
    let width = width.max(1);
    let focused = ctx.focused_id == Some(id);
    let marker = if focused { "› " } else { "  " };
    let label = format!("{marker}{}:", sanitize_inline(label));
    let mut lines = vec![selectable_line(label, focused, width, ctx.theme)];
    let mut cursor = None;

    let control = ctx.controls.iter().find(|control| control.id() == id);
    if let Some(ExtensionUiControlState::Input {
        composer,
        secret: state_secret,
        ..
    }) = control
    {
        let secret = *state_secret || secret;
        if composer.is_empty()
            && !focused
            && let Some(placeholder) = placeholder
        {
            let placeholder = sanitize_inline(placeholder);
            lines.push(Line::from(Span::styled(
                truncate_with_ellipsis(&placeholder, width),
                ctx.theme.dim,
            )));
            return Block {
                lines,
                cursor: None,
            };
        }
        let (content_lines, cursor_row, cursor_col) = if secret {
            masked_lines(composer, width, ctx.theme)
        } else {
            let rendered = composer.render(width, ctx.theme);
            (
                rendered.lines,
                rendered.cursor_row as usize,
                rendered.cursor_col as usize,
            )
        };
        let start_row = lines.len();
        lines.extend(content_lines);
        if focused && start_row + cursor_row < lines.len() {
            cursor = Some(CursorSpec {
                row: start_row + cursor_row,
                col: cursor_col.min(width.saturating_sub(1)),
            });
        }
        return Block { lines, cursor };
    }

    let fallback = default.unwrap_or("");
    if let Some(placeholder) = placeholder
        && fallback.is_empty()
        && !focused
    {
        let placeholder = sanitize_inline(placeholder);
        lines.push(Line::from(Span::styled(
            truncate_with_ellipsis(&placeholder, width),
            ctx.theme.dim,
        )));
    } else {
        let displayed = if secret {
            "•".repeat(fallback.chars().count())
        } else {
            fallback.to_string()
        };
        lines.push(fit_line(
            Line::from(Span::styled(displayed, ctx.theme.base)),
            width,
        ));
        if focused {
            cursor = Some(CursorSpec {
                row: lines.len() - 1,
                col: 0,
            });
        }
    }
    Block { lines, cursor }
}

fn render_form(
    fields: &[UiNode],
    submit_label: Option<&str>,
    ctx: &RenderContext<'_>,
    width: usize,
) -> Block {
    let mut lines = Vec::new();
    let mut cursor = None;
    for field in fields {
        let child = render_node(field, ctx, width);
        if let Some(child_cursor) = child.cursor {
            cursor = Some(CursorSpec {
                row: lines.len() + child_cursor.row,
                col: child_cursor.col,
            });
        }
        lines.extend(child.lines);
    }
    if let Some(label) = submit_label {
        let label = sanitize_inline(label);
        let label = label.trim();
        if !label.is_empty() {
            let text = format!("[ {label} ]");
            lines.push(Line::from(Span::styled(
                truncate_with_ellipsis(&text, width.max(1)),
                ctx.theme.dim,
            )));
        }
    }
    Block { lines, cursor }
}

fn render_row(children: &[UiNode], ctx: &RenderContext<'_>, width: usize) -> Block {
    let width = width.max(1);
    if children.is_empty() {
        return Block {
            lines: Vec::new(),
            cursor: None,
        };
    }
    let blocks: Vec<Block> = children
        .iter()
        .map(|child| render_node(child, ctx, width))
        .collect();
    let widths: Vec<usize> = blocks
        .iter()
        .map(|block| block.lines.iter().map(line_width).max().unwrap_or(0))
        .collect();
    let gap = 2usize;
    let total_width =
        widths.iter().sum::<usize>() + gap.saturating_mul(children.len().saturating_sub(1));
    if total_width <= width {
        let height = blocks
            .iter()
            .map(|block| block.lines.len())
            .max()
            .unwrap_or(0);
        let mut lines = Vec::with_capacity(height);
        let mut cursor = None;
        for row in 0..height {
            let mut spans: Vec<Span<'static>> = Vec::new();
            let mut x_offset = 0usize;
            for (index, block) in blocks.iter().enumerate() {
                let child_width = widths[index];
                if index > 0 {
                    spans.push(Span::raw(" ".repeat(gap)));
                    x_offset += gap;
                }
                if let Some(line) = block.lines.get(row) {
                    spans.extend(line.spans.iter().cloned());
                    let used = line_width(line);
                    if used < child_width {
                        spans.push(Span::raw(" ".repeat(child_width - used)));
                    }
                } else if child_width > 0 {
                    spans.push(Span::raw(" ".repeat(child_width)));
                }
                if cursor.is_none()
                    && let Some(child_cursor) = block.cursor
                    && child_cursor.row == row
                {
                    cursor = Some(CursorSpec {
                        row,
                        col: x_offset + child_cursor.col,
                    });
                }
                x_offset += child_width;
            }
            lines.push(fit_line(Line::from(spans), width));
        }
        return Block { lines, cursor };
    }
    let mut lines = Vec::new();
    let mut cursor = None;
    for block in blocks {
        if let Some(child_cursor) = block.cursor {
            cursor = Some(CursorSpec {
                row: lines.len() + child_cursor.row,
                col: child_cursor.col,
            });
        }
        lines.extend(block.lines);
    }
    Block { lines, cursor }
}

fn render_node(node: &UiNode, ctx: &RenderContext<'_>, width: usize) -> Block {
    match node {
        UiNode::Text { text, link } => render_text(text, link.as_deref(), ctx, width),
        UiNode::Row { children } => render_row(children, ctx, width),
        UiNode::Select {
            id, label, options, ..
        } => render_select(id, label, options, ctx, width),
        UiNode::Confirm { id, label, default } => render_confirm(id, label, *default, ctx, width),
        UiNode::Input {
            id,
            label,
            placeholder,
            default,
            secret,
            ..
        } => render_input(
            id,
            label,
            placeholder.as_deref(),
            default.as_deref(),
            *secret,
            ctx,
            width,
        ),
        UiNode::Form {
            fields,
            submit_label,
        } => render_form(fields, submit_label.as_deref(), ctx, width),
        UiNode::List { items } => render_list(items, ctx, width),
        UiNode::Progress {
            label,
            current,
            total,
        } => render_progress(label.as_deref(), *current, *total, ctx, width),
    }
}

pub(crate) struct ExtensionUiViewState<'a> {
    pub extension: &'a str,
    pub document: &'a UiDocument,
    pub controls: &'a [ExtensionUiControlState],
    pub focus: usize,
    pub scroll: usize,
}

pub(crate) fn extension_ui_view(
    state: ExtensionUiViewState<'_>,
    width: usize,
    body_cap: usize,
    theme: &Theme,
) -> ModalView {
    let ExtensionUiViewState {
        extension,
        document,
        controls,
        focus,
        scroll,
    } = state;
    let width = width.max(1);
    let focused_id = controls.get(focus).map(|control| control.id());
    let title = document
        .title
        .as_deref()
        .map(str::trim)
        .filter(|title| !title.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| {
            if extension.trim().is_empty() {
                "Extension UI".to_string()
            } else {
                extension.to_string()
            }
        });
    let hints = if controls.is_empty() {
        HINTS_PLAIN
    } else {
        HINTS_CONTROLS
    };
    if body_cap == 0 {
        return ModalView {
            title,
            lines: Vec::new(),
            hints,
            cursor: None,
        };
    }
    let ctx = RenderContext {
        controls,
        focused_id,
        theme,
    };
    let mut block = render_node_document(&document.body, &ctx, width);
    if block.lines.len() > MAX_EXTENSION_UI_LINES {
        block.lines.truncate(MAX_EXTENSION_UI_LINES - 1);
        block.lines.push(Line::from(Span::styled(
            truncate_with_ellipsis("… (content truncated)", width),
            theme.dim,
        )));
        if block
            .cursor
            .as_ref()
            .is_some_and(|cursor| cursor.row >= block.lines.len())
        {
            block.cursor = None;
        }
    }
    let total = block.lines.len();
    let max_scroll = total.saturating_sub(body_cap);
    let start = scroll.min(max_scroll);
    let visible = block.lines.len().saturating_sub(start).min(body_cap);
    let cursor = block.cursor.and_then(|cursor| {
        if cursor.row >= start && cursor.row < start + visible {
            Some(CursorSpec {
                row: cursor.row - start,
                col: cursor.col,
            })
        } else {
            None
        }
    });
    let lines = block.lines.into_iter().skip(start).take(body_cap).collect();
    ModalView {
        title,
        lines,
        hints,
        cursor,
    }
}

fn render_node_document(nodes: &[UiNode], ctx: &RenderContext<'_>, width: usize) -> Block {
    let mut lines = Vec::new();
    let mut cursor = None;
    for node in nodes {
        let block = render_node(node, ctx, width);
        if let Some(child_cursor) = block.cursor {
            cursor = Some(CursorSpec {
                row: lines.len() + child_cursor.row,
                col: child_cursor.col,
            });
        }
        lines.extend(block.lines);
    }
    Block { lines, cursor }
}
