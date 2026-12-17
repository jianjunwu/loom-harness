//! Slash-command palette popup anchored above the composer.

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, Padding, Paragraph};

use crate::app::AppState;
use crate::theme::Theme;

use super::composer::composer_window;
use super::format::{sanitize_inline, spans_width, truncate_spans};

const MAX_PALETTE_WIDTH: u16 = 72;
const MIN_PALETTE_WIDTH: u16 = 10;
const MAX_VISIBLE_ROWS: usize = 7;

/// Draw the slash-command palette over the bottom of the transcript area.
///
/// The popup never covers the composer, attachments row, or footer because it
/// is clamped to `transcript` and aligned to its bottom edge.
pub(crate) fn render_palette(
    frame: &mut Frame<'_>,
    area: Rect,
    transcript: Rect,
    state: &AppState,
    theme: &Theme,
) {
    if !state.palette.is_active() {
        return;
    }
    let matches = state.palette.matches();
    if matches.is_empty() || transcript.width < 3 || transcript.height < 3 {
        return;
    }

    let width = MAX_PALETTE_WIDTH
        .min(area.width.saturating_sub(2).max(MIN_PALETTE_WIDTH))
        .min(area.width);
    if width < 3 {
        return;
    }
    let desired_height = (matches.len().min(MAX_VISIBLE_ROWS) + 2) as u16;
    let height = desired_height.min(transcript.height);
    if height < 3 {
        return;
    }
    let x = area.x + (area.width - width) / 2;
    let y = transcript.y + transcript.height - height;
    let rect = Rect::new(x, y, width, height);

    let block = Block::bordered()
        .title(Line::from(Span::styled("Commands", theme.accent)))
        .border_style(theme.border)
        .style(theme.base)
        .padding(Padding::horizontal(1));
    let inner = block.inner(rect);
    frame.render_widget(Clear, rect);
    frame.render_widget(block, rect);
    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let inner_width = inner.width as usize;
    let selected = state
        .palette
        .selected_index()
        .min(matches.len().saturating_sub(1));
    let (offset, rows) = composer_window(matches.len(), selected, inner.height as usize);
    let mut lines = Vec::with_capacity(rows);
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
        lines.push(Line::from(row));
    }
    frame.render_widget(Paragraph::new(lines).style(theme.base), inner);
}
