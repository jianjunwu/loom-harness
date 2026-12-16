use std::collections::{HashMap, HashSet};

use loom_core::{LoomError, Message, Role};

use crate::entry::{EntryId, EntryKind, SessionEntry};

#[derive(Debug, Clone, PartialEq)]
pub struct Session {
    pub id: String,
    pub entries: Vec<SessionEntry>,
    pub leaf: Option<EntryId>,
}

impl Session {
    pub fn get(&self, id: &str) -> Option<&SessionEntry> {
        self.entries.iter().find(|entry| entry.id == id)
    }

    pub fn children(&self, parent_id: Option<&str>) -> Vec<&SessionEntry> {
        self.entries
            .iter()
            .filter(|entry| entry.parent_id.as_deref() == parent_id)
            .collect()
    }

    /// Entries from root to (and including) `leaf`, in order. Errors on unknown leaf or cycle.
    pub fn path(&self, leaf: &str) -> Result<Vec<&SessionEntry>, LoomError> {
        let mut current = self
            .get(leaf)
            .ok_or_else(|| LoomError::session(format!("unknown leaf: {leaf}")))?;
        let mut visited: HashSet<&str> = HashSet::new();
        let mut reversed = Vec::new();
        loop {
            if !visited.insert(current.id.as_str()) {
                return Err(LoomError::session("branch cycle detected"));
            }
            reversed.push(current);
            match current.parent_id.as_deref() {
                None => break,
                Some(parent_id) => match self.get(parent_id) {
                    Some(parent) => current = parent,
                    None => {
                        return Err(LoomError::session(format!("dangling parentId {parent_id}")));
                    }
                },
            }
        }
        reversed.reverse();
        Ok(reversed)
    }

    /// Same as `path`, using `self.leaf`; `Ok(vec![])` when leaf is `None`.
    pub fn current_path(&self) -> Result<Vec<&SessionEntry>, LoomError> {
        match self.leaf.as_deref() {
            None => Ok(Vec::new()),
            Some(leaf) => self.path(leaf),
        }
    }

    /// Project the transcript for the current leaf.
    pub fn project(&self) -> Result<Vec<Message>, LoomError> {
        let path = self.current_path()?;
        project_messages(&path)
    }

    /// Project the transcript for an explicit leaf.
    pub fn project_at(&self, leaf: &str) -> Result<Vec<Message>, LoomError> {
        let path = self.path(leaf)?;
        project_messages(&path)
    }
}

/// Validate path linkage and return entries in root->leaf order.
///
/// The slice is expected to be a path, but may arrive in any order; we walk
/// parents from the last entry to reconstruct the chain and detect cycles and
/// dangling parent ids.
fn validated_path<'a>(path: &[&'a SessionEntry]) -> Result<Vec<&'a SessionEntry>, LoomError> {
    if path.is_empty() {
        return Ok(Vec::new());
    }
    let mut by_id: HashMap<&str, &'a SessionEntry> = HashMap::with_capacity(path.len());
    for entry in path {
        if by_id.insert(entry.id.as_str(), *entry).is_some() {
            return Err(LoomError::session("branch cycle detected"));
        }
    }
    let mut visited: HashSet<&str> = HashSet::with_capacity(path.len());
    let mut reversed = Vec::with_capacity(path.len());
    let mut current = *path.last().expect("path is non-empty");
    loop {
        if !visited.insert(current.id.as_str()) {
            return Err(LoomError::session("branch cycle detected"));
        }
        reversed.push(current);
        match current.parent_id.as_deref() {
            None => break,
            Some(parent_id) => match by_id.get(parent_id) {
                Some(parent) => current = *parent,
                None => {
                    return Err(LoomError::session(format!("dangling parentId {parent_id}")));
                }
            },
        }
    }
    reversed.reverse();
    Ok(reversed)
}

/// Effective projection messages paired with their backing entry id (if any).
///
/// A synthetic compaction summary message has no backing entry id (`None`).
pub(crate) fn effective_messages(
    path: &[&SessionEntry],
) -> Result<Vec<(Option<EntryId>, Message)>, LoomError> {
    let ordered = validated_path(path)?;

    // Find the last compaction entry on the path. v2 boundaries use
    // `first_kept_entry_id` (inclusive); legacy v1 entries use
    // `replaces_up_to` (exclusive).
    let mut compaction: Option<(EntryId, bool, String)> = None;
    for entry in &ordered {
        if let EntryKind::Compaction {
            summary,
            replaces_up_to,
            first_kept_entry_id,
            ..
        } = &entry.kind
        {
            match first_kept_entry_id {
                Some(first_kept) => {
                    compaction = Some((first_kept.clone(), true, summary.clone()));
                }
                None => {
                    compaction = Some((replaces_up_to.clone(), false, summary.clone()));
                }
            }
        }
    }

    let (keep_from, summary) = match compaction {
        Some((boundary_id, inclusive, summary)) => {
            let pos = ordered
                .iter()
                .position(|entry| entry.id == boundary_id)
                .ok_or_else(|| {
                    LoomError::session(format!("compaction boundary {boundary_id} not on path"))
                })?;
            let keep_from = if inclusive { pos } else { pos + 1 };
            (Some(keep_from), Some(summary))
        }
        None => (None, None),
    };

    let mut out = Vec::new();

    if let Some(summary) = summary {
        out.push((
            None,
            Message::user(format!("[compaction summary]\n{summary}")),
        ));
    }

    for (idx, entry) in ordered.iter().enumerate() {
        if keep_from.is_some_and(|start| idx < start) {
            continue;
        }
        match &entry.kind {
            // v2 assembles the system prompt at request time; legacy System
            // messages are migrated on load, but skip them defensively.
            EntryKind::Message { message } => {
                if message.role == Role::System {
                    continue;
                }
                out.push((Some(entry.id.clone()), message.clone()));
            }
            EntryKind::BranchSummary { summary, .. } => {
                out.push((
                    Some(entry.id.clone()),
                    Message::user(format!("[branch summary]\n{summary}")),
                ));
            }
            EntryKind::ModelChange { .. }
            | EntryKind::Compaction { .. }
            | EntryKind::Custom { .. }
            | EntryKind::Usage { .. }
            | EntryKind::PromptSnapshot { .. }
            | EntryKind::PendingInteraction { .. }
            | EntryKind::InteractionResolved { .. } => {}
        }
    }

    Ok(out)
}

/// Apply message selection + compaction over a root->leaf path.
pub fn project_messages(path: &[&SessionEntry]) -> Result<Vec<Message>, LoomError> {
    Ok(effective_messages(path)?
        .into_iter()
        .map(|(_, message)| message)
        .collect())
}
