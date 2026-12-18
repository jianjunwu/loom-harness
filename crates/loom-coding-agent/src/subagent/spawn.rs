use std::path::{Path, PathBuf};

use loom_core::{ErrorKind, LoomError};
use loom_session::{EntryKind, Session};
use loom_subagent::{ChildSessionHandle, ChildSessionSpec, ParentChildRecord, SubagentDefinition};
use serde_json::{Value, json};

use super::worktree::{create_worktree, remove_worktree};
use super::{SubagentContext, SubagentHost};

/// Fields pinned in a child session's `Custom("subagent")` metadata entry at
/// spawn time so cold resumes can rebuild the child without the parent model.
#[derive(Debug, Clone)]
pub(crate) struct ChildMetadata {
    pub(crate) parent_session_id: Option<String>,
    pub(crate) definition_spec: Option<SubagentDefinition>,
    pub(crate) depth: Option<usize>,
    pub(crate) worktree: bool,
    pub(crate) worktree_path: Option<PathBuf>,
}

pub(crate) fn child_metadata(session: &Session) -> Option<ChildMetadata> {
    session.entries.iter().rev().find_map(|entry| {
        let EntryKind::Custom {
            namespace: Some(namespace),
            data,
        } = &entry.kind
        else {
            return None;
        };
        if namespace != "subagent"
            || data.get("record").is_some()
            || data.get("parent_session_id").is_none()
        {
            return None;
        }
        let worktree_path = data
            .get("worktree_path")
            .and_then(Value::as_str)
            .map(PathBuf::from);
        Some(ChildMetadata {
            parent_session_id: data
                .get("parent_session_id")
                .and_then(Value::as_str)
                .map(str::to_string),
            definition_spec: data
                .get("definition_spec")
                .cloned()
                .and_then(|value| serde_json::from_value::<SubagentDefinition>(value).ok()),
            depth: data
                .get("depth")
                .and_then(Value::as_u64)
                .and_then(|depth| usize::try_from(depth).ok()),
            worktree: data
                .get("worktree")
                .and_then(Value::as_bool)
                .unwrap_or(false)
                || worktree_path.is_some(),
            worktree_path,
        })
    })
}

fn cleanup_spawned_child(context: &SubagentContext, child_id: &str, worktree_path: Option<&Path>) {
    if let Some(path) = worktree_path {
        let _ = remove_worktree(&context.workspace, path);
    }
    let _ = context.store.delete(child_id);
}

impl SubagentHost {
    /// Create a persisted child session; `worktree` is recorded in the
    /// coding-agent's subagent session metadata entry.
    pub async fn spawn_child_with_worktree(
        &self,
        spec: ChildSessionSpec,
        worktree: bool,
    ) -> Result<ChildSessionHandle, LoomError> {
        let context = self.context()?;
        let definition_spec = serde_json::to_value(&spec.definition).map_err(|error| {
            LoomError::new(
                ErrorKind::Internal,
                format!("failed to serialize subagent definition: {error}"),
            )
        })?;
        let child = context.store.create()?;
        let worktree_path = if worktree {
            match create_worktree(&context.workspace, &child.id) {
                Ok(path) => Some(path),
                Err(error) => {
                    let _ = context.store.delete(&child.id);
                    return Err(error);
                }
            }
        } else {
            None
        };
        let mut data = json!({
            "parent_session_id": spec.parent_session_id.clone(),
            "parent_entry_id": spec.parent_entry_id.clone(),
            "mode": "fresh",
            "name": spec.name.clone(),
            "worktree": worktree,
            "depth": spec.depth,
            "definition_spec": definition_spec,
        });
        if let Some(path) = &worktree_path {
            data["worktree_path"] = json!(path.display().to_string());
        }
        if let Err(error) = context.store.append(
            &child.id,
            EntryKind::Custom {
                namespace: Some("subagent".to_string()),
                data,
            },
        ) {
            cleanup_spawned_child(&context, &child.id, worktree_path.as_deref());
            return Err(error);
        }
        let parent_record =
            match serde_json::to_value(ParentChildRecord::from_spec(&spec, child.id.clone())) {
                Ok(value) => value,
                Err(error) => {
                    cleanup_spawned_child(&context, &child.id, worktree_path.as_deref());
                    return Err(LoomError::new(
                        ErrorKind::Internal,
                        format!("failed to serialize parent-child record: {error}"),
                    ));
                }
            };
        if let Err(error) = context.store.append(
            &spec.parent_session_id,
            EntryKind::Custom {
                namespace: Some("subagent".to_string()),
                data: parent_record,
            },
        ) {
            cleanup_spawned_child(&context, &child.id, worktree_path.as_deref());
            return Err(error);
        }
        Ok(ChildSessionHandle {
            child_session_id: child.id,
            mode: spec.mode,
        })
    }
}
