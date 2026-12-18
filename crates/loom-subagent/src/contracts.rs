use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use loom_core::error::LoomError;

use crate::definition::SubagentDefinition;

fn default_child_depth() -> usize {
    1
}

/// How a child session's transcript begins.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChildSessionMode {
    /// Empty transcript, only the child's own prompt.
    Fresh,
}

/// Request to create a child session from a parent.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChildSessionSpec {
    pub parent_session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_entry_id: Option<String>,
    pub mode: ChildSessionMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Resolved definition pinned at spawn time.
    #[serde(default)]
    pub definition: SubagentDefinition,
    /// Depth of the child being spawned (root agent is 0, direct child is 1).
    #[serde(default = "default_child_depth")]
    pub depth: usize,
}

impl ChildSessionSpec {
    pub fn new(parent_session_id: impl Into<String>, mode: ChildSessionMode) -> Self {
        Self {
            parent_session_id: parent_session_id.into(),
            parent_entry_id: None,
            mode,
            name: None,
            definition: SubagentDefinition::default(),
            depth: default_child_depth(),
        }
    }

    pub fn with_parent_entry(mut self, entry_id: impl Into<String>) -> Self {
        self.parent_entry_id = Some(entry_id.into());
        self
    }

    pub fn with_name(mut self, name: impl Into<String>) -> Self {
        self.name = Some(name.into());
        self
    }

    pub fn with_definition(mut self, definition: SubagentDefinition) -> Self {
        self.definition = definition;
        self
    }

    pub fn with_depth(mut self, depth: usize) -> Self {
        self.depth = depth;
        self
    }
}

/// Result of spawning a child session.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChildSessionHandle {
    pub child_session_id: String,
    pub mode: ChildSessionMode,
}

/// Durable parent-child link persisted alongside sessions.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ParentChildRecord {
    pub parent_session_id: String,
    pub child_session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_entry_id: Option<String>,
    pub mode: ChildSessionMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub definition: Option<String>,
}

impl ParentChildRecord {
    pub fn from_spec(spec: &ChildSessionSpec, child_session_id: impl Into<String>) -> Self {
        let definition = {
            let name = spec.definition.name.trim();
            (!name.is_empty()).then(|| spec.definition.name.clone())
        };
        Self {
            parent_session_id: spec.parent_session_id.clone(),
            child_session_id: child_session_id.into(),
            parent_entry_id: spec.parent_entry_id.clone(),
            mode: spec.mode,
            name: spec.name.clone(),
            definition,
        }
    }
}

/// Lifecycle notifications emitted for a sub-agent run. `Completed` and
/// `Failed` are terminal; a launcher emits exactly one of them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SubAgentEvent {
    Started {
        child_session_id: String,
        mode: ChildSessionMode,
    },
    Message {
        from: String,
        to: String,
        #[serde(default)]
        content: Value,
    },
    Completed {
        child_session_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        summary: Option<String>,
    },
    Failed {
        child_session_id: String,
        error: String,
    },
}

impl SubAgentEvent {
    pub fn started(child_session_id: impl Into<String>, mode: ChildSessionMode) -> Self {
        Self::Started {
            child_session_id: child_session_id.into(),
            mode,
        }
    }

    pub fn message(from: impl Into<String>, to: impl Into<String>, content: Value) -> Self {
        Self::Message {
            from: from.into(),
            to: to.into(),
            content,
        }
    }

    pub fn completed(child_session_id: impl Into<String>, summary: Option<String>) -> Self {
        Self::Completed {
            child_session_id: child_session_id.into(),
            summary,
        }
    }

    pub fn failed(child_session_id: impl Into<String>, error: impl Into<String>) -> Self {
        Self::Failed {
            child_session_id: child_session_id.into(),
            error: error.into(),
        }
    }
}

/// Spawns child sessions; apps implement against persistent session storage.
#[async_trait]
pub trait ChildSessionLauncher: Send + Sync {
    async fn spawn_child(&self, spec: ChildSessionSpec) -> Result<ChildSessionHandle, LoomError>;
}
