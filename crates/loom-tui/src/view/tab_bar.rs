//! Shell tab bar row composition.

use ratatui::text::{Line, Span};

use crate::app::AppState;
use crate::theme::Theme;

use super::format::{sanitize_inline, truncate_spans};

/// Whether the state carries a tab bar worth rendering.
pub(crate) fn tab_bar_visible(state: &AppState) -> bool {
    state.tab_bar().is_some_and(|bar| bar.tabs.len() > 1)
}

/// Compose the tab bar row for `state`, truncated to `width` cells.
///
/// Hidden when fewer than two tabs are present so the single-tab layout stays
/// unchanged. Active tabs use selection styling, unread tabs carry a leading
/// `*`, and disconnected tabs carry a trailing marker.
pub(crate) fn tab_bar_line(state: &AppState, width: usize, theme: &Theme) -> Option<Line<'static>> {
    if width == 0 {
        return None;
    }
    let bar = state.tab_bar()?;
    if bar.tabs.len() <= 1 {
        return None;
    }
    let mut spans: Vec<Span<'static>> = Vec::new();
    for (index, tab) in bar.tabs.iter().enumerate() {
        if index > 0 {
            spans.push(Span::styled(" │ ", theme.dim));
        }
        if tab.unread {
            spans.push(Span::styled("*", theme.warning));
        }
        let label = sanitize_inline(&tab.label);
        let label = label.trim();
        let mut text = if label.is_empty() {
            "(session)".to_string()
        } else {
            label.to_string()
        };
        let connection = sanitize_inline(&tab.connection_label);
        let connection = connection.trim();
        if !connection.is_empty() {
            text.push_str(" @ ");
            text.push_str(connection);
        }
        if tab.disconnected {
            text.push_str(" (disconnected)");
        }
        let style = if tab.active {
            theme.selection
        } else {
            theme.footer
        };
        spans.push(Span::styled(format!(" {text} "), style));
    }
    Some(Line::from(truncate_spans(&spans, width)))
}
