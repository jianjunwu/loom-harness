//! Rendering for tool call headers, outputs, and write/edit diffs.
//!
//! Tool argument shapes mirror the built-in coding-agent tools: `bash`
//! (`command`), `read` (`path`, `offset`, `limit`), `write` (`path`,
//! `content`), `edit` (`path`, `old_string`, `new_string`, `replace_all`),
//! `grep` (`pattern`, `path`, `glob`), `glob` (`pattern`, `path`), and `ls`
//! (`path`). No dependency on the coding agent crate is required; callers
//! pass raw JSON arguments from the protocol.

use ratatui::style::Style;
use ratatui::text::{Line, Span};
use serde_json::Value;

use crate::diff::render_file_diff;
use crate::theme::Theme;
use crate::width::{sanitize_text, wrap_line};

/// Collapsed line count for shell output.
const BASH_COLLAPSED_LINES: usize = 6;
/// Collapsed line count for non-shell tool output.
const TOOL_COLLAPSED_LINES: usize = 4;
/// Maximum lines emitted in expanded mode.
const EXPANDED_LINE_CAP: usize = 400;
/// Truncation notice for outputs cut by [`EXPANDED_LINE_CAP`].
const EXPANDED_TRUNCATED_NOTICE: &str = "more lines (truncated)";

/// Execution status of a tool call in the transcript.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolStatus {
    /// The tool call is still in flight.
    Running,
    /// The tool call returned.
    Done,
}

/// Transcript-facing view of one tool call.
#[derive(Debug, Clone, Copy)]
pub struct ToolView<'a> {
    /// Tool name as reported by the model.
    pub name: &'a str,
    /// Raw JSON arguments.
    pub arguments: &'a Value,
    /// Whether the call is running or finished.
    pub status: ToolStatus,
    /// Captured output; `None` while no output is available.
    pub output: Option<&'a str>,
    /// Whether the tool failed.
    pub is_error: bool,
    /// Wall-clock duration when known.
    pub duration_ms: Option<u64>,
    /// Whether upstream output was already truncated.
    pub truncated: bool,
}

fn single_line(text: &str) -> String {
    sanitize_text(text).replace('\n', " ")
}

fn str_arg<'a>(args: &'a Value, keys: &[&str]) -> Option<&'a str> {
    for key in keys {
        if let Some(value) = args.get(*key).and_then(Value::as_str) {
            return Some(value);
        }
    }
    None
}

fn u64_arg(args: &Value, key: &str) -> Option<u64> {
    args.get(key).and_then(Value::as_u64)
}

fn tool_span(text: impl Into<String>, theme: &Theme) -> Span<'static> {
    Span::styled(text.into(), theme.tool)
}

fn base_span(text: impl Into<String>, theme: &Theme) -> Span<'static> {
    Span::styled(text.into(), theme.base)
}

fn dim_span(text: impl Into<String>, theme: &Theme) -> Span<'static> {
    Span::styled(text.into(), theme.dim)
}

fn header_spans(name: &str, arguments: &Value, theme: &Theme) -> Vec<Span<'static>> {
    match name {
        "bash" => {
            let command = str_arg(arguments, &["command"]).unwrap_or("");
            vec![
                Span::styled("$ ", theme.tool),
                base_span(single_line(command), theme),
            ]
        }
        "read" => {
            let path = str_arg(arguments, &["path"]).unwrap_or("");
            let mut spans = vec![
                tool_span("read ", theme),
                base_span(single_line(path), theme),
            ];
            let offset = u64_arg(arguments, "offset");
            let limit = u64_arg(arguments, "limit");
            if offset.is_some() || limit.is_some() {
                let mut parts = Vec::new();
                if let Some(offset) = offset {
                    parts.push(format!("offset {offset}"));
                }
                if let Some(limit) = limit {
                    parts.push(format!("limit {limit}"));
                }
                spans.push(dim_span(format!(" ({})", parts.join(", ")), theme));
            }
            spans
        }
        "write" => {
            let path = str_arg(arguments, &["path"]).unwrap_or("");
            vec![
                tool_span("write ", theme),
                base_span(single_line(path), theme),
            ]
        }
        "edit" => {
            let path = str_arg(arguments, &["path"]).unwrap_or("");
            vec![
                tool_span("edit ", theme),
                base_span(single_line(path), theme),
            ]
        }
        "grep" => {
            let pattern = str_arg(arguments, &["pattern"]).unwrap_or("");
            let mut spans = vec![
                tool_span("grep ", theme),
                base_span(single_line(pattern), theme),
            ];
            if let Some(path) = str_arg(arguments, &["path"]) {
                spans.push(base_span(format!(" {}", single_line(path)), theme));
            }
            if let Some(glob) = str_arg(arguments, &["glob"]) {
                spans.push(dim_span(format!(" (glob: {})", single_line(glob)), theme));
            }
            spans
        }
        "glob" => {
            let pattern = str_arg(arguments, &["pattern"]).unwrap_or("");
            let mut spans = vec![
                tool_span("glob ", theme),
                base_span(single_line(pattern), theme),
            ];
            if let Some(path) = str_arg(arguments, &["path"]) {
                spans.push(dim_span(format!(" in {}", single_line(path)), theme));
            }
            spans
        }
        "ls" => {
            let mut spans = vec![tool_span("ls", theme)];
            if let Some(path) = str_arg(arguments, &["path"]) {
                spans.push(base_span(format!(" {}", single_line(path)), theme));
            }
            spans
        }
        _ => {
            let empty = arguments.is_null()
                || arguments
                    .as_object()
                    .is_some_and(|object| object.is_empty());
            let mut spans = vec![tool_span(single_line(name), theme)];
            if !empty {
                let preview = serde_json::to_string(arguments).unwrap_or_default();
                spans.push(Span::raw(" "));
                spans.push(dim_span(single_line(&preview), theme));
            }
            spans
        }
    }
}

/// Render a one-line tool call header wrapped to `width`.
///
/// Recognized tools use compact forms (`$ cmd`, `read path`, `write path`,
/// `edit path`, `grep pattern`, `glob pattern`, `ls path`); unknown tools
/// show `name {json}` with a compact JSON preview in the dim style.
pub fn render_tool_call(
    name: &str,
    arguments: &Value,
    theme: &Theme,
    width: usize,
) -> Vec<Line<'static>> {
    let spans = header_spans(name, arguments, theme);
    wrap_line(Line::from(spans), width)
}

fn push_styled_wrapped(out: &mut Vec<Line<'static>>, text: &str, style: Style, width: usize) {
    let line = Line::from(vec![Span::styled(text.to_string(), style)]).style(style);
    out.extend(wrap_line(line, width));
}

fn metadata_line(
    is_error: bool,
    duration_ms: Option<u64>,
    theme: &Theme,
    width: usize,
) -> Option<Vec<Line<'static>>> {
    if !is_error && duration_ms.is_none() {
        return None;
    }
    let mut spans = Vec::new();
    if is_error {
        spans.push(Span::styled("error".to_string(), theme.error));
    }
    if let Some(duration) = duration_ms {
        if is_error {
            spans.push(Span::styled(" · ".to_string(), theme.dim));
        }
        spans.push(Span::styled(format!("{duration} ms"), theme.dim));
    }
    Some(wrap_line(Line::from(spans), width))
}

fn edit_diff(
    name: &str,
    arguments: &Value,
    theme: &Theme,
    width: usize,
) -> Option<Vec<Line<'static>>> {
    let path = str_arg(arguments, &["path"]);
    let lines = if name == "write" {
        let content = str_arg(arguments, &["content"])?;
        render_file_diff("", &sanitize_text(content), path, theme, width)
    } else {
        let old = str_arg(arguments, &["old_string", "old_text"])?;
        let new = str_arg(arguments, &["new_string", "new_text"])?;
        render_file_diff(&sanitize_text(old), &sanitize_text(new), path, theme, width)
    };
    (!lines.is_empty()).then_some(lines)
}

/// Render tool output with collapsed/expanded line limits and error styling.
///
/// `write` and `edit` render a diff when arguments carry content and the call
/// succeeded; otherwise output text is shown. Shell output collapses to six
/// lines, other tools to four; expanded output caps at 400 lines. Errors are
/// styled with `theme.error` and the first line carries an `error: ` marker.
/// Empty output from a successful call adds nothing; `duration_ms` and error
/// status add a dim metadata line.
// Public API mirrors `ToolView` fields and config; each argument is distinct.
#[allow(clippy::too_many_arguments)]
pub fn render_tool_output(
    name: &str,
    arguments: &Value,
    output: &str,
    is_error: bool,
    duration_ms: Option<u64>,
    expanded: bool,
    theme: &Theme,
    width: usize,
) -> Vec<Line<'static>> {
    if !is_error && let Some(diff) = edit_diff(name, arguments, theme, width) {
        let mut lines = diff;
        if let Some(meta) = metadata_line(false, duration_ms, theme, width) {
            lines.extend(meta);
        }
        return lines;
    }

    let mut lines = Vec::new();
    let line_style = if is_error { theme.error } else { theme.base };
    let cleaned = sanitize_text(output);
    let body = cleaned.trim_end_matches('\n');
    let raw_lines: Vec<&str> = if body.is_empty() {
        Vec::new()
    } else {
        body.split('\n').collect()
    };
    let collapsed_limit = if name == "bash" {
        BASH_COLLAPSED_LINES
    } else {
        TOOL_COLLAPSED_LINES
    };
    let limit = if expanded {
        EXPANDED_LINE_CAP
    } else {
        collapsed_limit
    };
    let shown = raw_lines.len().min(limit);
    for (index, line) in raw_lines.iter().take(shown).enumerate() {
        let spans = if is_error && index == 0 {
            vec![
                Span::styled("error: ", theme.error),
                Span::styled((*line).to_string(), theme.error),
            ]
        } else {
            vec![Span::styled((*line).to_string(), line_style)]
        };
        let styled = Line::from(spans).style(line_style);
        lines.extend(wrap_line(styled, width));
    }
    let remaining = raw_lines.len().saturating_sub(shown);
    if remaining > 0 {
        let notice = if expanded {
            format!("… {remaining} {EXPANDED_TRUNCATED_NOTICE}")
        } else {
            format!("… {remaining} more lines (Ctrl+O to expand)")
        };
        push_styled_wrapped(&mut lines, &notice, theme.dim, width);
    }
    if let Some(meta) = metadata_line(is_error, duration_ms, theme, width) {
        lines.extend(meta);
    }
    lines
}

/// Render a complete tool entry: call header, then output when present.
///
/// A `None` output renders only the call header. `Some("")` adds no output
/// lines beyond any metadata. `view.truncated` appends a dim truncation
/// notice after the output.
pub fn render_tool(
    view: &ToolView<'_>,
    expanded: bool,
    theme: &Theme,
    width: usize,
) -> Vec<Line<'static>> {
    let mut lines = render_tool_call(view.name, view.arguments, theme, width);
    if let Some(output) = view.output {
        lines.extend(render_tool_output(
            view.name,
            view.arguments,
            output,
            view.is_error,
            view.duration_ms,
            expanded,
            theme,
            width,
        ));
    }
    if view.truncated {
        push_styled_wrapped(&mut lines, "… output truncated", theme.dim, width);
    }
    lines
}
