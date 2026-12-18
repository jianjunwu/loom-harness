//! Slash-command palette popup anchored above the composer.

use ratatui::layout::Rect;
use ratatui::text::{Line, Span};

use crate::app::AppState;
use crate::theme::Theme;

use super::chrome::{box_inner, framed_box};
use super::composer::composer_window;
use super::format::{sanitize_inline, spans_width, truncate_spans};

const MAX_PALETTE_WIDTH: u16 = 72;
const MIN_PALETTE_WIDTH: u16 = 10;
pub(crate) const MAX_VISIBLE_ROWS: usize = 7;

/// Composed palette popup lines and area.
pub(crate) struct PaletteScene {
    pub area: Rect,
    pub lines: Vec<Line<'static>>,
}

/// Compute the popup rectangle clamped to the bottom of `transcript`.
pub(crate) fn palette_rect(area: Rect, transcript: Rect, rows: usize) -> Option<Rect> {
    if transcript.width < 3 || transcript.height < 3 {
        return None;
    }
    let width = MAX_PALETTE_WIDTH
        .min(area.width.saturating_sub(2).max(MIN_PALETTE_WIDTH))
        .min(area.width);
    if width < 3 {
        return None;
    }
    let desired_height = (rows.min(MAX_VISIBLE_ROWS) + 2) as u16;
    let height = desired_height.min(transcript.height);
    if height < 3 {
        return None;
    }
    let x = area.x + (area.width - width) / 2;
    let y = transcript.y + transcript.height - height;
    Some(Rect::new(x, y, width, height))
}

/// Compose the slash-command palette over the bottom of the transcript area.
///
/// The popup never covers the composer, attachments row, or footer because it
/// is clamped to `transcript` and aligned to its bottom edge.
pub(crate) fn compose_palette(
    area: Rect,
    transcript: Rect,
    state: &AppState,
    theme: &Theme,
) -> Option<PaletteScene> {
    if !state.palette.is_active() {
        return None;
    }
    let matches = state.palette.matches();
    if matches.is_empty() {
        return None;
    }
    let rect = palette_rect(area, transcript, matches.len())?;

    let inner = box_inner(rect);
    let mut inner_lines = Vec::new();
    if inner.width > 0 && inner.height > 0 {
        let inner_width = inner.width as usize;
        let selected = state
            .palette
            .selected_index()
            .min(matches.len().saturating_sub(1));
        let (offset, rows) = composer_window(matches.len(), selected, inner.height as usize);
        inner_lines.reserve(rows);
        for (index, command) in matches.iter().enumerate().skip(offset).take(rows) {
            let is_selected = index == selected;
            let mut spans = Vec::new();
            let marker = if is_selected { "› " } else { "  " };
            let marker_style = if is_selected {
                theme.selection
            } else {
                theme.dim
            };
            let name_style = if is_selected {
                theme.selection
            } else {
                theme.accent
            };
            let gap_style = if is_selected {
                theme.selection
            } else {
                theme.base
            };
            let desc_style = if is_selected {
                theme.selection
            } else {
                theme.dim
            };
            spans.push(Span::styled(marker, marker_style));
            spans.push(Span::styled(
                format!("/{}", sanitize_inline(&command.name)),
                name_style,
            ));
            spans.push(Span::styled("  ", gap_style));
            spans.push(Span::styled(
                sanitize_inline(&command.description),
                desc_style,
            ));
            let mut row = truncate_spans(&spans, inner_width);
            if is_selected {
                let used = spans_width(&row);
                if used < inner_width {
                    row.push(Span::styled(
                        " ".repeat(inner_width - used),
                        theme.selection,
                    ));
                }
            }
            inner_lines.push(Line::from(row));
        }
    }
    let title = Line::from(Span::styled("Commands", theme.accent));
    let lines = framed_box(rect, Some(&title), theme.border, &inner_lines);
    Some(PaletteScene { area: rect, lines })
}
