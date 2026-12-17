mod common;

use common::{assert_fits, assert_no_control, line_text, lines_to_text};
use loom_tui::{Theme, ToolStatus, ToolView, render_tool, render_tool_call, render_tool_output};
use serde_json::json;

fn bash_args(command: &str) -> serde_json::Value {
    json!({ "command": command })
}

#[test]
fn call_headers_match_builtin_tool_argument_shapes() {
    let theme = Theme::dark();

    let bash = render_tool_call("bash", &bash_args("ls -la"), &theme, 80);
    assert_eq!(lines_to_text(&bash), "$ ls -la");
    assert_eq!(bash[0].spans[0].style, theme.tool);

    let read = render_tool_call(
        "read",
        &json!({"path": "src/lib.rs", "offset": 10, "limit": 20}),
        &theme,
        80,
    );
    assert_eq!(
        lines_to_text(&read),
        "read src/lib.rs (offset 10, limit 20)"
    );

    let read_plain = render_tool_call("read", &json!({"path": "README.md"}), &theme, 80);
    assert_eq!(lines_to_text(&read_plain), "read README.md");

    let write = render_tool_call(
        "write",
        &json!({"path": "notes.txt", "content": "hello"}),
        &theme,
        80,
    );
    assert_eq!(lines_to_text(&write), "write notes.txt");

    let edit = render_tool_call(
        "edit",
        &json!({"path": "src/main.rs", "old_string": "a", "new_string": "b"}),
        &theme,
        80,
    );
    assert_eq!(lines_to_text(&edit), "edit src/main.rs");

    let grep = render_tool_call(
        "grep",
        &json!({"pattern": "fn main", "path": "src", "glob": "*.rs"}),
        &theme,
        80,
    );
    assert_eq!(lines_to_text(&grep), "grep fn main src (glob: *.rs)");

    let glob = render_tool_call(
        "glob",
        &json!({"pattern": "**/*.rs", "path": "crates"}),
        &theme,
        80,
    );
    assert_eq!(lines_to_text(&glob), "glob **/*.rs in crates");

    let ls = render_tool_call("ls", &json!({"path": "src"}), &theme, 80);
    assert_eq!(lines_to_text(&ls), "ls src");
    let ls_default = render_tool_call("ls", &json!({}), &theme, 80);
    assert_eq!(lines_to_text(&ls_default), "ls");

    let generic = render_tool_call("custom_tool", &json!({"query": "files"}), &theme, 80);
    assert_eq!(lines_to_text(&generic), "custom_tool {\"query\":\"files\"}");
    let generic_empty = render_tool_call("empty_tool", &json!({}), &theme, 80);
    assert_eq!(lines_to_text(&generic_empty), "empty_tool");
}

#[test]
fn call_header_wraps_to_width_and_sanitizes() {
    let theme = Theme::dark();
    let lines = render_tool_call(
        "bash",
        &bash_args("echo this is a long command line that must wrap across rows"),
        &theme,
        20,
    );
    assert_fits(&lines, 20);
    assert!(lines.len() > 1);
    assert_eq!(lines[0].spans[0].content, "$ ");

    let dirty = render_tool_call(
        "bash",
        &bash_args("echo \x1b[31mred\x1b[0m\x1b]0;title\x07"),
        &theme,
        80,
    );
    assert_no_control(&dirty);
    assert_eq!(lines_to_text(&dirty), "$ echo red");
}

#[test]
fn bash_output_collapses_and_expands() {
    let theme = Theme::dark();
    let args = bash_args("seq");
    let output = (0..10)
        .map(|index| format!("line {index}"))
        .collect::<Vec<_>>()
        .join("\n");

    let collapsed = render_tool_output("bash", &args, &output, false, None, false, &theme, 80);
    assert_eq!(
        lines_to_text(&collapsed),
        "line 0\nline 1\nline 2\nline 3\nline 4\nline 5\n… 4 more lines (Ctrl+O to expand)"
    );
    let summary = collapsed.last().expect("summary");
    assert_eq!(summary.style.fg, theme.dim.fg);
    assert!(summary.spans.iter().all(|span| span.style == theme.dim));

    let expanded = render_tool_output("bash", &args, &output, false, None, true, &theme, 80);
    assert_eq!(expanded.len(), 10);
    assert!(lines_to_text(&expanded).ends_with("line 9"));
}

#[test]
fn expanded_output_has_line_cap() {
    let theme = Theme::dark();
    let args = bash_args("many");
    let output = (0..450)
        .map(|index| format!("row {index}"))
        .collect::<Vec<_>>()
        .join("\n");
    let lines = render_tool_output("bash", &args, &output, false, None, true, &theme, 80);
    assert_eq!(lines.len(), 401);
    assert_eq!(line_text(&lines[399]), "row 399");
    assert_eq!(line_text(&lines[400]), "… 50 more lines (truncated)");
    assert_eq!(lines[400].style.fg, theme.dim.fg);
}

#[test]
fn other_tools_collapse_after_four_lines() {
    let theme = Theme::dark();
    let args = json!({"path": "src"});
    let output = "a\nb\nc\nd\ne\nf";
    let collapsed = render_tool_output("read", &args, output, false, None, false, &theme, 80);
    assert_eq!(
        lines_to_text(&collapsed),
        "a\nb\nc\nd\n… 2 more lines (Ctrl+O to expand)"
    );
    let expanded = render_tool_output("read", &args, output, false, None, true, &theme, 80);
    assert_eq!(lines_to_text(&expanded), output);
}

#[test]
fn write_renders_content_as_additions() {
    let theme = Theme::dark();
    let args = json!({"path": "notes.txt", "content": "alpha\nbeta\n"});
    let lines = render_tool_output(
        "write",
        &args,
        "wrote 12 bytes",
        false,
        None,
        false,
        &theme,
        80,
    );
    let text = lines_to_text(&lines);
    assert!(text.starts_with("notes.txt\n"));
    assert!(text.contains("+alpha"));
    assert!(text.contains("+beta"));
    assert!(!text.contains("wrote 12 bytes"));
    let added: Vec<_> = lines
        .iter()
        .filter(|line| line_text(line).starts_with('+'))
        .collect();
    assert_eq!(added.len(), 2);
    assert!(added.iter().all(|line| line.style == theme.tool_diff_add));
}

#[test]
fn edit_renders_old_and_new_strings_as_diff() {
    let theme = Theme::dark();
    let args = json!({
        "path": "src/main.rs",
        "old_string": "let x = 1;\n",
        "new_string": "let x = 2;\n"
    });
    let lines = render_tool_output("edit", &args, "edited", false, None, false, &theme, 80);
    let text = lines_to_text(&lines);
    assert!(text.starts_with("src/main.rs\n"));
    assert!(text.contains("-let x = 1;"));
    assert!(text.contains("+let x = 2;"));
    assert!(
        lines
            .iter()
            .any(|line| line_text(line) == "-let x = 1;" && line.style == theme.tool_diff_del)
    );
    assert!(
        lines
            .iter()
            .any(|line| line_text(line) == "+let x = 2;" && line.style == theme.tool_diff_add)
    );
}

#[test]
fn edit_accepts_old_text_and_new_text_aliases() {
    let theme = Theme::dark();
    let args = json!({
        "path": "a.txt",
        "old_text": "one",
        "new_text": "two"
    });
    let lines = render_tool_output("edit", &args, "", false, None, false, &theme, 80);
    let text = lines_to_text(&lines);
    assert!(text.contains("-one"));
    assert!(text.contains("+two"));
}

#[test]
fn failed_write_falls_back_to_error_output() {
    let theme = Theme::dark();
    let args = json!({"path": "denied.txt", "content": "secret"});
    let lines = render_tool_output(
        "write",
        &args,
        "permission denied",
        true,
        Some(12),
        false,
        &theme,
        80,
    );
    let text = lines_to_text(&lines);
    assert!(text.starts_with("error: permission denied"));
    assert!(!text.contains("+secret"));
    assert!(lines.iter().any(|line| line_text(line) == "error · 12 ms"));
    let output_line = lines
        .iter()
        .find(|line| line_text(line) == "error: permission denied")
        .expect("error line");
    assert_eq!(output_line.style, theme.error);
    assert!(
        output_line
            .spans
            .iter()
            .all(|span| span.style == theme.error)
    );
}

#[test]
fn write_without_content_or_unchanged_diff_falls_back_to_output() {
    let theme = Theme::dark();
    let args = json!({"path": "empty.txt", "content": ""});
    let lines = render_tool_output(
        "write",
        &args,
        "wrote 0 bytes",
        false,
        None,
        false,
        &theme,
        80,
    );
    assert_eq!(lines_to_text(&lines), "wrote 0 bytes");

    let edit_args = json!({"path": "a", "old_string": "same", "new_string": "same"});
    let lines = render_tool_output(
        "edit",
        &edit_args,
        "no change",
        false,
        None,
        false,
        &theme,
        80,
    );
    assert_eq!(lines_to_text(&lines), "no change");
}

#[test]
fn error_output_is_styled_and_metadata_reports_error_and_duration() {
    let theme = Theme::dark();
    let args = bash_args("false");
    let lines = render_tool_output(
        "bash",
        &args,
        "boom\nsecond",
        true,
        Some(42),
        false,
        &theme,
        80,
    );
    assert_eq!(lines_to_text(&lines), "error: boom\nsecond\nerror · 42 ms");
    let first = &lines[0];
    assert!(first.spans.iter().all(|span| span.style == theme.error));
    assert_eq!(line_text(&lines[1]), "second");
    assert_eq!(lines[1].style, theme.error);
    let meta = lines.last().expect("metadata");
    assert_eq!(meta.spans[0].content, "error");
    assert_eq!(meta.spans[0].style, theme.error);
    let duration_span = meta
        .spans
        .iter()
        .find(|span| span.content.contains("42 ms"))
        .expect("duration span");
    assert_eq!(duration_span.style.fg, theme.dim.fg);
}

#[test]
fn duration_without_error_renders_dim_metadata() {
    let theme = Theme::dark();
    let args = json!({"path": "src"});
    let lines = render_tool_output("read", &args, "ok", false, Some(7), false, &theme, 80);
    assert_eq!(lines_to_text(&lines), "ok\n7 ms");
    let meta = lines.last().unwrap();
    assert!(meta.spans.iter().all(|span| span.style.fg == theme.dim.fg));
}

#[test]
fn empty_output_adds_nothing() {
    let theme = Theme::dark();
    let args = json!({"path": "src"});
    assert!(render_tool_output("read", &args, "", false, None, false, &theme, 80).is_empty());
    assert!(render_tool_output("bash", &args, "\n\n", false, None, false, &theme, 80).is_empty());
    // Error with empty output still reports the error metadata line.
    let error = render_tool_output("bash", &args, "", true, None, false, &theme, 80);
    assert_eq!(lines_to_text(&error), "error");
}

#[test]
fn output_lines_wrap_and_keep_style() {
    let theme = Theme::dark();
    let args = bash_args("long");
    let long = "x".repeat(95);
    let lines = render_tool_output("bash", &args, &long, false, None, true, &theme, 20);
    assert_eq!(lines.len(), 5);
    assert_fits(&lines, 20);
    assert!(lines.iter().all(|line| line.style == theme.base));
    let rejoined: String = lines.iter().map(line_text).collect();
    assert_eq!(rejoined, long);

    let err_lines = render_tool_output("bash", &args, &long, true, None, true, &theme, 20);
    let first = &err_lines[0];
    assert!(first.style == theme.error);
    assert!(first.spans.iter().all(|span| span.style == theme.error));
    assert_fits(&err_lines, 20);
}

#[test]
fn output_sanitizes_escapes_and_tabs() {
    let theme = Theme::dark();
    let args = bash_args("dirty");
    let lines = render_tool_output(
        "bash",
        &args,
        "a\tb \x1b[31mred\x1b[0m\x1b]0;title\x07",
        false,
        None,
        true,
        &theme,
        80,
    );
    assert_no_control(&lines);
    assert_eq!(lines_to_text(&lines), "a    b red");
}

#[test]
fn render_tool_combines_header_and_output() {
    let theme = Theme::dark();
    let args = bash_args("echo hi");
    let output = "hi\n";
    let view = ToolView {
        name: "bash",
        arguments: &args,
        status: ToolStatus::Done,
        output: Some(output),
        is_error: false,
        duration_ms: Some(5),
        truncated: false,
    };
    let lines = render_tool(&view, false, &theme, 80);
    assert_eq!(lines_to_text(&lines), "$ echo hi\nhi\n5 ms");

    let running = ToolView {
        status: ToolStatus::Running,
        output: None,
        duration_ms: None,
        ..view
    };
    let lines = render_tool(&running, false, &theme, 80);
    assert_eq!(lines_to_text(&lines), "$ echo hi");

    let empty = ToolView {
        output: Some(""),
        status: ToolStatus::Done,
        duration_ms: None,
        ..view
    };
    assert_eq!(
        lines_to_text(&render_tool(&empty, false, &theme, 80)),
        "$ echo hi"
    );

    let truncated = ToolView {
        truncated: true,
        duration_ms: None,
        ..view
    };
    let lines = render_tool(&truncated, false, &theme, 80);
    assert_eq!(lines_to_text(&lines), "$ echo hi\nhi\n… output truncated");
    assert_eq!(lines.last().unwrap().style.fg, theme.dim.fg);
}

#[test]
fn render_tool_collapses_by_default_and_expands_on_request() {
    let theme = Theme::dark();
    let args = json!({"path": "a"});
    let output = (0..8)
        .map(|index| index.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    let view = ToolView {
        name: "read",
        arguments: &args,
        status: ToolStatus::Done,
        output: Some(&output),
        is_error: false,
        duration_ms: None,
        truncated: false,
    };
    assert_eq!(
        lines_to_text(&render_tool(&view, false, &theme, 80)),
        "read a\n0\n1\n2\n3\n… 4 more lines (Ctrl+O to expand)"
    );
    assert_eq!(
        lines_to_text(&render_tool(&view, true, &theme, 80)),
        "read a\n0\n1\n2\n3\n4\n5\n6\n7"
    );
}
