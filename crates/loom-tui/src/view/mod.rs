//! Frame renderer that maps [`AppState`] onto a ratatui frame.
//!
//! Rendering is read-only apart from updating the app viewport and refreshing
//! the transcript render cache. Terminal lifecycle, input, and RPC execution
//! belong to the runner.

mod composer;
mod footer;
mod format;
mod modal;
mod palette;
mod pickers;

#[cfg(test)]
mod tests;

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::widgets::{Block, Padding, Paragraph};

use crate::app::AppState;
use crate::editor::ComposerRender;
use crate::theme::Theme;

use composer::{composer_window, compute_layout};

/// Render the complete terminal UI for the current application state.
///
/// Layout from top to bottom: transcript viewport, optional attachments row,
/// bordered composer, one-line footer. The slash palette overlays the bottom
/// of the transcript; an open modal is drawn last, centered over the frame.
pub fn render_frame(frame: &mut Frame<'_>, state: &mut AppState, theme: &Theme) {
    let area = frame.area();
    state.set_viewport(area.width as usize, area.height as usize);
    frame.render_widget(Block::default().style(theme.base), area);
    if area.width == 0 || area.height == 0 {
        return;
    }

    let composer_render = state.composer.render(state.composer_width(), theme);
    let layout = compute_layout(
        area,
        !state.attachments.is_empty(),
        composer_render.lines.len(),
    );

    if layout.transcript.height > 0 {
        let width = layout.transcript.width as usize;
        let height = layout.transcript.height as usize;
        let options = state.render_options();
        let lines = state
            .transcript
            .render_visible(width, height, theme, options);
        frame.render_widget(Paragraph::new(lines).style(theme.base), layout.transcript);
    }

    if let Some(rect) = layout.attachments {
        let names: Vec<String> = state
            .attachments
            .iter()
            .map(|chip| chip.name.clone())
            .collect();
        let line = composer::attachments_line(&names, rect.width as usize, theme);
        frame.render_widget(Paragraph::new(line).style(theme.base), rect);
    }

    let modal_open = !state.modals.is_empty();
    if let Some(rect) = layout.composer {
        render_composer_box(frame, rect, &composer_render, modal_open, theme);
    }

    if let Some(rect) = layout.footer {
        let line = footer::footer_line(state, rect.width as usize, theme);
        frame.render_widget(Paragraph::new(line).style(theme.base), rect);
    }

    if !modal_open {
        palette::render_palette(frame, area, layout.transcript, state, theme);
    }
    if let Some(modal) = state.modals.top() {
        modal::render_modal(frame, area, modal, theme);
    }
}

fn render_composer_box(
    frame: &mut Frame<'_>,
    rect: Rect,
    rendered: &ComposerRender,
    modal_open: bool,
    theme: &Theme,
) {
    let block = Block::bordered()
        .border_style(theme.border)
        .style(theme.base)
        .padding(Padding::horizontal(1));
    let inner = block.inner(rect);
    frame.render_widget(block, rect);
    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let cursor_row = rendered.cursor_row as usize;
    let (offset, rows) = composer_window(rendered.lines.len(), cursor_row, inner.height as usize);
    if rows > 0 && offset < rendered.lines.len() {
        let end = (offset + rows).min(rendered.lines.len());
        let lines = rendered.lines[offset..end].to_vec();
        frame.render_widget(Paragraph::new(lines).style(theme.base), inner);
    }
    if !modal_open && cursor_row >= offset && cursor_row < offset + rows {
        let col = (rendered.cursor_col as usize).min(inner.width.saturating_sub(1) as usize);
        let x = inner.x + col as u16;
        let y = inner.y + (cursor_row - offset) as u16;
        frame.set_cursor_position((x, y));
    }
}
