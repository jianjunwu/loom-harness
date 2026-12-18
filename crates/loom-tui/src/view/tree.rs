//! Session entry-tree modal rendering.

use std::collections::BTreeSet;

use loom_app_client::{SessionTreeNode, SessionTreeResult};
use ratatui::text::{Line, Span};

use crate::app::{TreeRow, flatten_tree};
use crate::theme::Theme;
use crate::width::truncate_with_ellipsis;

use super::composer::composer_window;
use super::format::{sanitize_inline, styled_row};
use super::modal::ModalView;
use super::pickers::PickerArea;

const HINTS_TREE_PICKER: &str = "Enter switch · s switch+summary · f fork · ←/→ fold · Esc close";

fn placeholder_line(text: &str, width: usize, theme: &Theme) -> Line<'static> {
    Line::from(Span::styled(truncate_with_ellipsis(text, width), theme.dim))
}

fn node_tag(node: &SessionTreeNode) -> String {
    let tag = node
        .role
        .as_deref()
        .map(str::trim)
        .filter(|role| !role.is_empty())
        .unwrap_or(node.kind.as_str());
    sanitize_inline(tag)
}

fn node_label(node: &SessionTreeNode) -> String {
    let raw = node
        .label
        .as_deref()
        .or(node.summary.as_deref())
        .unwrap_or("");
    let cleaned = sanitize_inline(raw);
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        "(empty)".to_string()
    } else {
        trimmed.to_string()
    }
}

fn tree_row_text(row: &TreeRow, tree: &SessionTreeResult, leaf: Option<&str>) -> String {
    let node = &tree.nodes[row.node_index];
    let toggle = if row.has_children {
        if row.expanded { "▾ " } else { "▸ " }
    } else {
        "  "
    };
    let mut text = format!(
        "{}{}[{}] {}",
        row.prefix,
        toggle,
        node_tag(node),
        node_label(node)
    );
    if node.on_path {
        text.push_str(" *");
    }
    if leaf == Some(node.id.as_str()) {
        text.push_str(" (leaf)");
    }
    text
}

pub(crate) fn tree_picker_view(
    tree: Option<&SessionTreeResult>,
    selected: usize,
    collapsed: &BTreeSet<String>,
    error: Option<&str>,
    area: PickerArea<'_>,
) -> ModalView {
    let PickerArea {
        width,
        body_cap,
        theme,
    } = area;
    let mut lines = Vec::new();
    if body_cap > 0 {
        if let Some(error) = error {
            lines.push(Line::from(Span::styled(
                truncate_with_ellipsis(&sanitize_inline(error), width),
                theme.warning,
            )));
        } else if let Some(tree) = tree {
            if tree.nodes.is_empty() {
                lines.push(placeholder_line("no entries", width, theme));
            } else {
                let rows = flatten_tree(tree, collapsed);
                if rows.is_empty() {
                    lines.push(placeholder_line("no entries", width, theme));
                } else {
                    let selected = selected.min(rows.len() - 1);
                    let (offset, visible) = composer_window(rows.len(), selected, body_cap);
                    let leaf = tree
                        .leaf
                        .as_deref()
                        .or_else(|| tree.active_path.last().map(String::as_str));
                    for (index, row) in rows.iter().enumerate().skip(offset).take(visible) {
                        let text = tree_row_text(row, tree, leaf);
                        lines.push(styled_row(&text, index == selected, width, theme));
                    }
                }
            }
        } else {
            lines.push(placeholder_line("loading...", width, theme));
        }
    }
    ModalView {
        title: "Session tree".to_string(),
        lines,
        hints: HINTS_TREE_PICKER,
        cursor: None,
    }
}
