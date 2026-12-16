use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::LoomError;

/// How a child session's transcript begins.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChildSessionMode {
    /// Empty transcript, only the child's own prompt.
    Fresh,
    /// Copy the parent transcript up to the fork point.
    Fork,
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
    #[serde(default, skip_serializing_if = "is_false")]
    pub worktree: bool,
}

fn is_false(value: &bool) -> bool {
    !*value
}

impl ChildSessionSpec {
    pub fn new(parent_session_id: impl Into<String>, mode: ChildSessionMode) -> Self {
        Self {
            parent_session_id: parent_session_id.into(),
            parent_entry_id: None,
            mode,
            name: None,
            worktree: false,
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

    pub fn with_worktree(mut self, worktree: bool) -> Self {
        self.worktree = worktree;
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
}

impl ParentChildRecord {
    pub fn from_spec(spec: &ChildSessionSpec, child_session_id: impl Into<String>) -> Self {
        Self {
            parent_session_id: spec.parent_session_id.clone(),
            child_session_id: child_session_id.into(),
            parent_entry_id: spec.parent_entry_id.clone(),
            mode: spec.mode,
            name: spec.name.clone(),
        }
    }
}

/// Message routed between agents (parent-child or sibling).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentMessage {
    pub from: String,
    pub to: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(default)]
    pub content: Value,
}

impl AgentMessage {
    pub fn new(from: impl Into<String>, to: impl Into<String>, content: Value) -> Self {
        Self {
            from: from.into(),
            to: to.into(),
            kind: None,
            content,
        }
    }

    pub fn with_kind(mut self, kind: impl Into<String>) -> Self {
        self.kind = Some(kind.into());
        self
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

/// Asynchronous mailbox between agents. `receive` returns `None` when no
/// message is queued for the recipient.
#[async_trait]
pub trait AgentMailbox: Send + Sync {
    async fn send(&self, message: AgentMessage) -> Result<(), LoomError>;
    async fn receive(&self, recipient: &str) -> Result<Option<AgentMessage>, LoomError>;
}
