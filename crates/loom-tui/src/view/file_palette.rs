//! `@` file-search popup anchored above the composer.

use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use crate::app::AppState;
use crate::theme::Theme;

use super::chrome::{box_inner, framed_box};
use super::composer::composer_window;
use super::format::{sanitize_inline, spans_width, truncate_spans};
use super::palette::palette_rect;

/// Rows needed by the file-search popup for layout reservation.
pub(crate) fn popup_rows(state: &AppState) -> usize {
    state.file_search.matches().len().max(1)
}

/// Compose the file-search popup over the bottom of the transcript area.
///
/// Mirrors the slash palette geometry and renders loading, empty, error, and
/// truncated states. Matched path character indices use accent styling; the
/// selected row carries the selection background with bold/underlined matches.
pub(crate) fn compose_file_palette(
    area: Rect,
    transcript: Rect,
    state: &AppState,
    theme: &Theme,
) -> Option<super::palette::PaletteScene> {
    if !state.file_search.is_open() {
        return None;
    }
    let rows = popup_rows(state);
    let rect = palette_rect(area, transcript, rows)?;
    let inner = box_inner(rect);
    let mut inner_lines = Vec::new();
    if inner.width > 0 && inner.height > 0 {
        let inner_width = inner.width as usize;
        let matches = state.file_search.matches();
        if let Some(error) = state.file_search.error() {
            inner_lines.push(message_line(error, theme.error, inner_width));
        } else if state.file_search.query().is_empty() {
            inner_lines.push(message_line(
                "Type a file name after @",
                theme.dim,
                inner_width,
            ));
        } else if matches.is_empty() && state.file_search.is_loading() {
            inner_lines.push(message_line("Searching files…", theme.dim, inner_width));
        } else if matches.is_empty() {
            inner_lines.push(message_line("No matching files", theme.dim, inner_width));
        } else {
            let selected = state
                .file_search
                .selected_index()
                .min(matches.len().saturating_sub(1));
            let (offset, visible) = composer_window(matches.len(), selected, inner.height as usize);
            inner_lines.reserve(visible);
            for (index, found) in matches.iter().enumerate().skip(offset).take(visible) {
                inner_lines.push(match_line(found, index == selected, inner_width, theme));
            }
        }
    }
    let title = if state.file_search.is_truncated() {
        Line::from(vec![
            Span::styled("Files", theme.accent),
            Span::styled(" (truncated)", theme.warning),
        ])
    } else {
        Line::from(Span::styled("Files", theme.accent))
    };
    let lines = framed_box(rect, Some(&title), theme.border, &inner_lines);
    Some(super::palette::PaletteScene { area: rect, lines })
}

fn message_line(text: &str, style: Style, width: usize) -> Line<'static> {
    let cleaned = sanitize_inline(text);
    Line::from(truncate_spans(&[Span::styled(cleaned, style)], width))
}

fn match_line(
    found: &loom_app_client::FileSearchMatch,
    selected: bool,
    width: usize,
    theme: &Theme,
) -> Line<'static> {
    let marker_style = if selected { theme.selection } else { theme.dim };
    let mut spans = vec![Span::styled(
        if selected { "› " } else { "  " },
        marker_style,
    )];
    spans.extend(path_spans(found, selected, theme));
    let mut row = truncate_spans(&spans, width);
    if selected {
        let used = spans_width(&row);
        if used < width {
            row.push(Span::styled(" ".repeat(width - used), theme.selection));
        }
    }
    Line::from(row)
}

fn path_spans(
    found: &loom_app_client::FileSearchMatch,
    selected: bool,
    theme: &Theme,
) -> Vec<Span<'static>> {
    let chars: Vec<char> = found.path.chars().collect();
    let mut marked = vec![false; chars.len()];
    for &index in &found.indices {
        if let Some(slot) = marked.get_mut(index) {
            *slot = true;
        }
    }
    let normal = if selected {
        theme.selection
    } else {
        theme.base
    };
    let highlighted = if selected {
        theme
            .selection
            .add_modifier(Modifier::BOLD | Modifier::UNDERLINED)
    } else {
        theme.accent
    };
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut run = String::new();
    let mut run_marked = false;
    for (char, is_marked) in chars.into_iter().zip(marked) {
        if char.is_control() {
            continue;
        }
        if !run.is_empty() && is_marked != run_marked {
            let style = if run_marked { highlighted } else { normal };
            spans.push(Span::styled(std::mem::take(&mut run), style));
        }
        run_marked = is_marked;
        run.push(char);
    }
    if !run.is_empty() {
        let style = if run_marked { highlighted } else { normal };
        spans.push(Span::styled(run, style));
    }
    spans
}
