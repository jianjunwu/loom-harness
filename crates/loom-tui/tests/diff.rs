mod common;

use common::{assert_fits, assert_no_control, line_text, lines_to_text};
use loom_tui::diff::{DIFF_TRUNCATED_NOTICE, MAX_DIFF_LINES};
use loom_tui::{Theme, render_file_diff, render_unified_diff};
use ratatui::style::Style;

const SAMPLE_DIFF: &str = concat!(
    "diff --git a/foo.rs b/foo.rs\n",
    "--- a/foo.rs\n",
    "+++ b/foo.rs\n",
    "@@ -1,3 +1,3 @@\n",
    " context line\n",
    "-old line\n",
    "+new line\n",
);

fn style_of_line(lines: &[ratatui::text::Line<'static>], text: &str) -> Style {
    let line = lines
        .iter()
        .find(|line| line_text(line) == text)
        .unwrap_or_else(|| panic!("missing line {text:?} in {:?}", lines_to_text(lines)));
    line.style
}

#[test]
fn unified_diff_styles_headers_hunks_add_and_del() {
    let theme = Theme::dark();
    let lines = render_unified_diff(SAMPLE_DIFF, &theme, 80);
    assert_eq!(
        lines_to_text(&lines),
        concat!(
            "diff --git a/foo.rs b/foo.rs\n",
            "--- a/foo.rs\n",
            "+++ b/foo.rs\n",
            "@@ -1,3 +1,3 @@\n",
            " context line\n",
            "-old line\n",
            "+new line",
        )
    );
    assert_eq!(
        style_of_line(&lines, "diff --git a/foo.rs b/foo.rs"),
        theme.dim
    );
    assert_eq!(style_of_line(&lines, "--- a/foo.rs"), theme.dim);
    assert_eq!(style_of_line(&lines, "+++ b/foo.rs"), theme.dim);
    assert_eq!(style_of_line(&lines, "@@ -1,3 +1,3 @@"), theme.accent);
    assert_eq!(style_of_line(&lines, " context line"), theme.base);
    assert_eq!(style_of_line(&lines, "-old line"), theme.tool_diff_del);
    assert_eq!(style_of_line(&lines, "+new line"), theme.tool_diff_add);
}

#[test]
fn unified_diff_wraps_long_lines_and_preserves_style() {
    let theme = Theme::dark();
    let added = format!("+{}", "a".repeat(50));
    let diff = format!("@@ -0,0 +1 @@\n{added}\n");
    let lines = render_unified_diff(&diff, &theme, 20);
    assert_eq!(lines.len(), 1 + 3);
    for line in &lines[1..] {
        assert_eq!(line.style, theme.tool_diff_add);
        assert!(
            line.spans
                .iter()
                .all(|span| span.style == theme.tool_diff_add)
        );
    }
    let rejoined: String = lines[1..].iter().map(line_text).collect();
    assert_eq!(rejoined, added);
    assert_fits(&lines, 20);
}

#[test]
fn unified_diff_sanitizes_escapes_and_handles_empty_input() {
    let theme = Theme::dark();
    let diff = "+safe \x1b[31mred\x1b[0m text\x1b]0;title\x07\n";
    let lines = render_unified_diff(diff, &theme, 80);
    assert_no_control(&lines);
    assert_eq!(lines_to_text(&lines), "+safe red text");
    assert!(render_unified_diff("", &theme, 80).is_empty());
    assert!(render_unified_diff("\n\n", &theme, 80).is_empty());
}

#[test]
fn file_diff_prepends_dim_path_header_and_omits_diffy_headers() {
    let theme = Theme::dark();
    let lines = render_file_diff("a\nb\n", "a\nc\n", Some("src/lib.rs"), &theme, 80);
    let text = lines_to_text(&lines);
    assert!(text.starts_with("src/lib.rs\n@@"), "text: {text}");
    assert!(!text.contains("--- original"));
    assert!(!text.contains("+++ modified"));
    assert_eq!(style_of_line(&lines, "src/lib.rs"), theme.dim);
    assert!(
        lines
            .iter()
            .any(|line| line_text(line) == "-b" && line.style == theme.tool_diff_del)
    );
    assert!(
        lines
            .iter()
            .any(|line| line_text(line) == "+c" && line.style == theme.tool_diff_add)
    );
}

#[test]
fn file_diff_without_path_starts_at_hunk() {
    let theme = Theme::dark();
    let lines = render_file_diff("old\n", "new\n", None, &theme, 80);
    assert!(
        lines[0]
            .spans
            .iter()
            .all(|span| span.content.starts_with("@@"))
    );
    assert_eq!(lines_to_text(&lines), "@@ -1 +1 @@\n-old\n+new");
}

#[test]
fn file_diff_handles_empty_old_and_new() {
    let theme = Theme::dark();
    let added = render_file_diff("", "alpha\nbeta\n", Some("new.txt"), &theme, 80);
    let added_text = lines_to_text(&added);
    assert!(added_text.contains("+alpha"));
    assert!(added_text.contains("+beta"));
    assert!(!added_text.contains("-alpha"));
    assert!(
        added
            .iter()
            .filter(|line| line_text(line).starts_with('+'))
            .all(|line| line.style == theme.tool_diff_add)
    );

    let removed = render_file_diff("alpha\nbeta\n", "", Some("old.txt"), &theme, 80);
    let removed_text = lines_to_text(&removed);
    assert!(removed_text.contains("-alpha"));
    assert!(removed_text.contains("-beta"));
    assert!(!removed_text.contains("+alpha"));
    assert!(
        removed
            .iter()
            .filter(|line| line_text(line).starts_with('-'))
            .all(|line| line.style == theme.tool_diff_del)
    );
}

#[test]
fn file_diff_identical_and_both_empty_return_empty() {
    let theme = Theme::dark();
    assert!(render_file_diff("same\n", "same\n", Some("a"), &theme, 80).is_empty());
    assert!(render_file_diff("", "", Some("a"), &theme, 80).is_empty());
    assert!(render_file_diff("", "", None, &theme, 80).is_empty());
}

#[test]
fn file_diff_sanitizes_path_and_content() {
    let theme = Theme::dark();
    let lines = render_file_diff("old", "new", Some("bad\x1b[31mpath\nname"), &theme, 80);
    assert_no_control(&lines);
    assert_eq!(line_text(&lines[0]), "badpath name");
}

#[test]
fn large_diff_is_truncated_with_dim_notice() {
    let theme = Theme::dark();
    let additions = (0..MAX_DIFF_LINES + 5)
        .map(|index| format!("+line {index}"))
        .collect::<Vec<_>>()
        .join("\n");
    let diff = format!("@@ -0,0 +1,{MAX_DIFF_LINES} @@\n{additions}\n");
    let lines = render_unified_diff(&diff, &theme, 80);
    assert_eq!(lines.len(), MAX_DIFF_LINES + 1);
    let last = lines.last().expect("notice line");
    assert_eq!(line_text(last), DIFF_TRUNCATED_NOTICE);
    assert_eq!(last.style, theme.dim);
}

#[test]
fn file_diff_large_content_is_truncated_with_notice() {
    let theme = Theme::dark();
    let new_content = (0..MAX_DIFF_LINES + 10)
        .map(|index| format!("line {index}"))
        .collect::<Vec<_>>()
        .join("\n");
    let lines = render_file_diff("", &new_content, Some("big.txt"), &theme, 80);
    assert_eq!(
        line_text(lines.last().expect("notice")),
        DIFF_TRUNCATED_NOTICE
    );
    assert!(lines.len() <= MAX_DIFF_LINES + 2);
}
