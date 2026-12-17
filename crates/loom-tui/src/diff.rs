//! Unified diff and file-diff rendering.
//!
//! Diff text is sanitized before splitting into styled rows and wrapped with
//! [`wrap_line`] so long lines keep their diff style across rows. Rendered
//! output is capped so a pathological patch cannot freeze the transcript.

use ratatui::style::Style;
use ratatui::text::{Line, Span};

use crate::theme::Theme;
use crate::width::{sanitize_text, wrap_line};

/// Maximum number of diff lines rendered before a truncation notice is shown.
pub const MAX_DIFF_LINES: usize = 2000;

/// Truncation notice appended when a diff exceeds [`MAX_DIFF_LINES`].
pub const DIFF_TRUNCATED_NOTICE: &str = "… diff truncated";

fn single_line(text: &str) -> String {
    sanitize_text(text).replace('\n', " ")
}

fn style_for_line(line: &str, theme: &Theme) -> Style {
    if line.starts_with("@@") {
        theme.accent
    } else if line.starts_with("diff --git")
        || line.starts_with("--- ")
        || line.starts_with("+++ ")
        || line.starts_with("index ")
        || line.starts_with("new file mode")
        || line.starts_with("deleted file mode")
        || line.starts_with("old mode")
        || line.starts_with("new mode")
        || line.starts_with("rename ")
        || line.starts_with("similarity index")
        || line.starts_with("\\ ")
    {
        theme.dim
    } else if line.starts_with('+') {
        theme.tool_diff_add
    } else if line.starts_with('-') {
        theme.tool_diff_del
    } else {
        theme.base
    }
}

fn styled_wrapped(text: &str, style: Style, width: usize) -> Vec<Line<'static>> {
    let line = Line::from(vec![Span::styled(text.to_string(), style)]).style(style);
    wrap_line(line, width)
}

/// Render unified diff text with add/remove/hunk/header styling.
///
/// Input is sanitized first. Lines longer than `width` wrap with the diff
/// style preserved. At most [`MAX_DIFF_LINES`] input lines are rendered; a
/// dim [`DIFF_TRUNCATED_NOTICE`] line is appended when input is cut. Empty
/// input returns an empty vector.
pub fn render_unified_diff(diff: &str, theme: &Theme, width: usize) -> Vec<Line<'static>> {
    if diff.is_empty() {
        return Vec::new();
    }
    let cleaned = sanitize_text(diff);
    let body = cleaned.trim_end_matches('\n');
    if body.is_empty() {
        return Vec::new();
    }

    let mut out = Vec::new();
    let mut truncated = false;
    for (index, line) in body.split('\n').enumerate() {
        if index >= MAX_DIFF_LINES {
            truncated = true;
            break;
        }
        let style = style_for_line(line, theme);
        out.extend(styled_wrapped(line, style, width));
    }
    if truncated {
        out.extend(styled_wrapped(DIFF_TRUNCATED_NOTICE, theme.dim, width));
    }
    out
}

/// Render a diff between two file contents.
///
/// When `path` is provided, a dim header line with that path is prepended.
/// Identical inputs produce an empty vector (there is nothing to show). Empty
/// old content renders as all additions and empty new content as all
/// deletions. The unified diff headers from `diffy` are omitted because the
/// path header replaces them. Output is capped like [`render_unified_diff`].
pub fn render_file_diff(
    old: &str,
    new: &str,
    path: Option<&str>,
    theme: &Theme,
    width: usize,
) -> Vec<Line<'static>> {
    if old == new {
        return Vec::new();
    }
    let patch = diffy::create_patch(old, new).to_string();
    let mut out = Vec::new();
    if let Some(path) = path {
        out.extend(styled_wrapped(&single_line(path), theme.dim, width));
    }
    let lines: Vec<&str> = patch.lines().collect();
    let skip = if lines.len() >= 2
        && lines.first().is_some_and(|line| line.starts_with("--- "))
        && lines.get(1).is_some_and(|line| line.starts_with("+++ "))
    {
        2
    } else {
        0
    };
    let body = lines[skip..].join("\n");
    out.extend(render_unified_diff(&body, theme, width));
    out
}
