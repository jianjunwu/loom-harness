//! Session entry-tree picker state: deterministic flattening, collapse state,
//! key handling, and tree/leaf RPC outcome application.

use std::collections::{BTreeSet, HashMap};

use loom_app_client::{ClientError, SessionSwitchLeafResult, SessionTreeResult};

use crate::action::Action;
use crate::input::KeyStroke;

use super::effects::Effect;
use super::modal_keys::{ModalKeyOutcome, move_selection, plain_char};
use super::modals::{MODAL_SCROLL_PAGE, Modal};
use super::state::AppState;

/// One visible row of the flattened session tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TreeRow {
    /// Index into [`SessionTreeResult::nodes`].
    pub node_index: usize,
    /// Nesting depth, with root nodes at depth 0.
    pub depth: usize,
    /// Branch connector prefix drawn before the expand/collapse marker.
    pub prefix: String,
    /// Whether the node has visible children in the tree.
    pub has_children: bool,
    /// Whether the node's children are currently visible.
    pub expanded: bool,
}

/// Flatten the session tree into visible rows in pre-order.
///
/// Children are ordered by their position in `tree.nodes`, which the server
/// returns in log order. Nodes whose parent id is missing or unknown become
/// roots, and cycles are broken by visiting each node once. Collapsed nodes
/// keep their row visible but omit their descendants.
pub(crate) fn flatten_tree(tree: &SessionTreeResult, collapsed: &BTreeSet<String>) -> Vec<TreeRow> {
    let mut index_by_id: HashMap<&str, usize> = HashMap::new();
    for (index, node) in tree.nodes.iter().enumerate() {
        index_by_id.entry(node.id.as_str()).or_insert(index);
    }
    let mut children: Vec<Vec<usize>> = vec![Vec::new(); tree.nodes.len()];
    let mut roots = Vec::new();
    for (index, node) in tree.nodes.iter().enumerate() {
        let parent = node
            .parent_id
            .as_deref()
            .and_then(|parent_id| index_by_id.get(parent_id).copied());
        match parent {
            Some(parent_index) if parent_index != index => children[parent_index].push(index),
            _ => roots.push(index),
        }
    }

    let mut rows = Vec::new();
    let mut visited = vec![false; tree.nodes.len()];
    let mut stack: Vec<(usize, usize, String, String)> = roots
        .into_iter()
        .rev()
        .map(|index| (index, 0, String::new(), String::new()))
        .collect();
    let mut next_unvisited = 0;
    if stack.is_empty() && !tree.nodes.is_empty() {
        stack.push((0, 0, String::new(), String::new()));
    }
    while let Some((index, depth, prefix, descendants_indent)) = stack.pop() {
        if visited[index] {
            continue;
        }
        visited[index] = true;
        let child_indices: Vec<usize> = children[index]
            .iter()
            .copied()
            .filter(|child| !visited[*child])
            .collect();
        let node = &tree.nodes[index];
        let has_children = !child_indices.is_empty();
        let expanded = has_children && !collapsed.contains(node.id.as_str());
        rows.push(TreeRow {
            node_index: index,
            depth,
            prefix,
            has_children,
            expanded,
        });
        if expanded {
            let count = child_indices.len();
            for (position, child) in child_indices.into_iter().enumerate().rev() {
                let is_last = position + 1 == count;
                let connector = if is_last { "└─" } else { "├─" };
                let continuation = if is_last { "  " } else { "│ " };
                stack.push((
                    child,
                    depth + 1,
                    format!("{descendants_indent}{connector}"),
                    format!("{descendants_indent}{continuation}"),
                ));
            }
        } else if has_children {
            // Mark hidden descendants visited so the orphan/cycle fallback does
            // not surface collapsed nodes as new roots.
            let mut skipped = child_indices;
            while let Some(child) = skipped.pop() {
                if visited[child] {
                    continue;
                }
                visited[child] = true;
                skipped.extend(children[child].iter().copied().filter(|c| !visited[*c]));
            }
        }
        while next_unvisited < tree.nodes.len() && visited[next_unvisited] {
            next_unvisited += 1;
        }
        if stack.is_empty() && next_unvisited < tree.nodes.len() {
            stack.push((next_unvisited, 0, String::new(), String::new()));
        }
    }
    rows
}

fn switch_selected(tree: &SessionTreeResult, row: &TreeRow, summarize: bool) -> ModalKeyOutcome {
    let node = &tree.nodes[row.node_index];
    if tree.leaf.as_deref() == Some(node.id.as_str()) {
        return ModalKeyOutcome::None;
    }
    ModalKeyOutcome::Effect(Effect::SwitchLeaf {
        entry_id: node.id.clone(),
        summarize,
    })
}

/// Handle one key press for an open tree picker.
pub(crate) fn tree_picker_key(
    tree: Option<&SessionTreeResult>,
    selected: &mut usize,
    collapsed: &mut BTreeSet<String>,
    key: KeyStroke,
    action: Option<Action>,
) -> ModalKeyOutcome {
    if action == Some(Action::ModalCancel) {
        return ModalKeyOutcome::Close;
    }
    let Some(tree) = tree else {
        return ModalKeyOutcome::None;
    };
    let rows = flatten_tree(tree, collapsed);
    if rows.is_empty() {
        return ModalKeyOutcome::None;
    }
    let len = rows.len();
    let current = (*selected).min(len - 1);
    *selected = current;
    match action {
        Some(Action::ModalUp) => *selected = move_selection(current, -1, len),
        Some(Action::ModalDown) => *selected = move_selection(current, 1, len),
        Some(Action::ModalPageUp) => {
            *selected = move_selection(current, -(MODAL_SCROLL_PAGE as isize), len);
        }
        Some(Action::ModalPageDown) => {
            *selected = move_selection(current, MODAL_SCROLL_PAGE as isize, len);
        }
        Some(Action::ModalTop) => *selected = 0,
        Some(Action::ModalBottom) => *selected = len - 1,
        Some(Action::ModalPrev) => {
            let row = &rows[current];
            if row.has_children && row.expanded {
                collapsed.insert(tree.nodes[row.node_index].id.clone());
                let new_len = flatten_tree(tree, collapsed).len();
                *selected = current.min(new_len.saturating_sub(1));
            }
        }
        Some(Action::ModalNext) => {
            let row = &rows[current];
            if row.has_children && !row.expanded {
                collapsed.remove(&tree.nodes[row.node_index].id);
            }
        }
        Some(Action::ModalConfirm) => {
            return switch_selected(tree, &rows[current], false);
        }
        Some(_) => return ModalKeyOutcome::None,
        None => {
            if let Some(ch) = plain_char(key) {
                match ch.to_ascii_lowercase() {
                    's' => return switch_selected(tree, &rows[current], true),
                    'f' => {
                        let id = tree.nodes[rows[current].node_index].id.clone();
                        return ModalKeyOutcome::Effect(Effect::Fork(Some(id)));
                    }
                    _ => {}
                }
            }
        }
    }
    ModalKeyOutcome::None
}

impl AppState {
    fn apply_tree(&mut self, tree: SessionTreeResult) {
        let empty = BTreeSet::new();
        let rows = flatten_tree(&tree, &empty);
        let selected_index = tree
            .leaf
            .as_deref()
            .and_then(|leaf| {
                rows.iter().position(|row| {
                    tree.nodes
                        .get(row.node_index)
                        .is_some_and(|node| node.id == leaf)
                })
            })
            .unwrap_or(0);
        for modal in self.modals.iter_mut() {
            if let Modal::TreePicker {
                tree: slot,
                selected,
                collapsed,
                error,
            } = modal
            {
                *slot = Some(tree.clone());
                *selected = selected_index;
                *collapsed = BTreeSet::new();
                *error = None;
            }
        }
    }

    /// Apply the result of `session/tree` to an open tree picker.
    pub(crate) fn apply_tree_outcome(
        &mut self,
        session_id: String,
        result: Result<SessionTreeResult, ClientError>,
    ) -> Vec<Effect> {
        if session_id != self.session_id
            || !self
                .modals
                .iter()
                .any(|modal| matches!(modal, Modal::TreePicker { .. }))
        {
            return Vec::new();
        }
        match result {
            Ok(tree) => {
                if tree.session_id == self.session_id {
                    self.apply_tree(tree);
                }
            }
            Err(error) => {
                let message = format!("load tree: {error}");
                for modal in self.modals.iter_mut() {
                    if let Modal::TreePicker { error: slot, .. } = modal {
                        *slot = Some(message.clone());
                    }
                }
                self.report_error("load tree", &error);
            }
        }
        Vec::new()
    }

    /// Apply the result of `session/switch_leaf` to an open tree picker.
    pub(crate) fn apply_switch_leaf_outcome(
        &mut self,
        session_id: String,
        result: Result<SessionSwitchLeafResult, ClientError>,
    ) -> Vec<Effect> {
        if session_id != self.session_id {
            return Vec::new();
        }
        match result {
            Ok(switched) => {
                if switched.session_id != self.session_id {
                    return Vec::new();
                }
                self.modals
                    .retain(|modal| !matches!(modal, Modal::TreePicker { .. }));
                vec![Effect::ReloadTranscript]
            }
            Err(error) => {
                if self
                    .modals
                    .iter()
                    .any(|modal| matches!(modal, Modal::TreePicker { .. }))
                {
                    self.report_error("switch leaf", &error);
                }
                Vec::new()
            }
        }
    }
}
