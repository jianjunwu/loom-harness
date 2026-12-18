//! Fullscreen transcript selection and select-mode cursor highlighting.

use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use crate::app::AppState;
use crate::selection::{line_char_len, line_text, row_selection_range, step_grapheme};
use crate::term::TerminalMode;
use crate::theme::Theme;
use crate::transcript::TranscriptRow;

/// Patch selection backgrounds and the select-mode cursor onto visible rows.
///
/// Called after search highlighting so selected text stays visible over
/// search matches while preserving the search match modifiers.
pub(crate) fn highlight_rows(rows: &mut [TranscriptRow], state: &AppState, theme: &Theme) {
    if state.terminal_mode != TerminalMode::Fullscreen {
        return;
    }
    let selection_active = !state.selection.is_empty();
    let cursor = state
        .select_mode
        .is_active()
        .then(|| state.select_mode.cursor())
        .flatten();
    if !selection_active && cursor.is_none() {
        return;
    }

    let selection_style = theme.selection;
    let cursor_style = theme
        .accent
        .add_modifier(Modifier::REVERSED | Modifier::BOLD);
    for row in rows.iter_mut() {
        let (Some(cell_id), Some(line_index)) = (row.cell_id, row.line_index) else {
            continue;
        };
        let text = line_text(&row.line);
        let line_len = line_char_len(&row.line);
        if selection_active
            && let Some((from, to)) = row_selection_range(
                &state.transcript,
                &state.selection,
                cell_id,
                line_index,
                line_len,
            )
        {
            row.line = patch_line_range(&row.line, from, to, selection_style);
        }
        if let Some(point) = cursor
            && point.cell_id == cell_id
            && point.line_index == line_index
        {
            let from = point.char_offset.min(line_len);
            if from < line_len {
                let to = step_grapheme(&text, from, true).max(from + 1);
                row.line = patch_line_range(&row.line, from, to, cursor_style);
            }
        }
    }
}

fn patch_line_range(line: &Line<'static>, from: usize, to: usize, style: Style) -> Line<'static> {
    if from >= to {
        return line.clone();
    }
    let mut out: Vec<Span<'static>> = Vec::new();
    let mut pending = String::new();
    let mut pending_style: Option<Style> = None;
    let mut char_cursor = 0usize;
    for span in &line.spans {
        for ch in span.content.chars() {
            let next = span
                .style
                .patch(if char_cursor >= from && char_cursor < to {
                    style
                } else {
                    Style::default()
                });
            if pending_style == Some(next) {
                pending.push(ch);
            } else {
                if let Some(previous) = pending_style
                    && !pending.is_empty()
                {
                    out.push(Span::styled(std::mem::take(&mut pending), previous));
                }
                pending_style = Some(next);
                pending.push(ch);
            }
            char_cursor += 1;
        }
    }
    if let Some(previous) = pending_style
        && !pending.is_empty()
    {
        out.push(Span::styled(pending, previous));
    }
    let mut highlighted = Line::from(out);
    highlighted.style = line.style;
    highlighted.alignment = line.alignment;
    highlighted
}
